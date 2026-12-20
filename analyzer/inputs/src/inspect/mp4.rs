//! An MP4 box owns its wire syntax. The session index supplies the sample
//! boundaries from stbl / trun, which cannot be read from mdat in isolation.
use crate::Movie;
use crate::SampleFraming;
use std::{borrow::Cow, collections::HashMap, ops::Range};

use codec_opus::packet::OpusPacket;
use mp4_formats::{
    boxes::{SampleDescriptionBox, TrackBox},
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::BoxHeader,
    mp4_box::Mp4Box,
};
use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCoding, BitSpan, ByteCursor, ByteReader, FieldSpec, NodeId, NodeStatus, ScopeTarget,
    StructSchema, SyntaxNode, SyntaxTree, SyntaxValue, WireCodecError, WireDecode, WireInspect,
    WireInspectWith, WireSchema,
};

use super::{InspectView, VideoParameters, inspect_target_bytes};
use crate::{
    AnalysisSession, ByteBacking, FrameId, FrameKind, MediaFrame,
    ingest::mp4::{Mp4DescriptionStatus, Mp4Record},
};

#[derive(WireSchema)]
#[wire(name = "media_samples")]
#[wire_transient(sample)]
#[wire_transient(sample_group)]
struct Samples;

/// The time and track fields are resolved from the sample tables, fragment
/// defaults and edits. Only sample_data occupies bytes inside this extent.
#[derive(WireSchema)]
#[wire(name = "mp4_sample")]
#[wire_computed(track_id)]
#[wire_computed(sample_description_index)]
#[wire_computed(configuration_generation)]
#[wire_computed(container_sync)]
#[wire_computed(sync_explicit)]
#[wire_computed(delivered)]
#[wire_computed(discontinuity_sequence)]
#[wire_computed(timescale, unit = "ticks/s")]
#[wire_computed(source_dts, unit = "ticks")]
#[wire_computed(composition_offset, unit = "ticks")]
#[wire_computed(sample_duration, unit = "ticks")]
#[wire_computed(decode_time_ns, unit = "ns")]
#[wire_computed(presentation_time_ns, unit = "ns")]
#[wire_transient(sample_data)]
struct Sample;

impl WireInspectWith<&Mp4Record> for Sample {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, r: &Mp4Record) -> Result<Self, Self::Error> {
        let clock = r
            .clock()
            .ok_or(WireCodecError::InvalidData("MP4 sample clock missing"))?;
        let f = &Self::F;
        c.computed(f.track_id, || {
            (SyntaxValue::UInt(r.source.track_id.into()), None)
        });
        c.computed(f.sample_description_index, || {
            (SyntaxValue::UInt(r.source.description_index.into()), None)
        });
        if r.config.is_some() {
            c.computed(f.configuration_generation, || {
                (SyntaxValue::UInt(r.source.generation), None)
            });
        }
        if let Some(sync) = r.sync {
            c.computed(f.container_sync, || (SyntaxValue::Bool(sync.is_sync), None));
            c.computed(f.sync_explicit, || (SyntaxValue::Bool(sync.explicit), None));
        }
        c.computed(f.delivered, || (SyntaxValue::Bool(r.delivered), None));
        if let Some(sequence) = r.discontinuity_sequence {
            c.computed(f.discontinuity_sequence, || {
                (SyntaxValue::UInt(sequence), None)
            });
        }
        c.computed(f.timescale, || {
            (SyntaxValue::UInt(clock.timescale.get().into()), None)
        });
        c.computed(f.source_dts, || (SyntaxValue::UInt(clock.dts), None));
        c.computed(f.composition_offset, || {
            (SyntaxValue::Int(clock.composition_offset), None)
        });
        c.computed(f.sample_duration, || {
            (SyntaxValue::UInt(clock.duration.into()), None)
        });
        c.computed(f.decode_time_ns, || (SyntaxValue::UInt(r.dts_ns), None));
        c.computed(f.presentation_time_ns, || {
            (SyntaxValue::UInt(r.pts_ns), None)
        });
        c.remaining_bytes(f.sample_data);
        Ok(Self)
    }
}

pub(super) fn inspect_sample(
    session: &AnalysisSession,
    frame: Option<FrameId>,
    slice: &Bytes,
    parameters: &VideoParameters,
) -> (Bytes, SyntaxTree, Option<String>) {
    let Some((frame, record)) =
        frame.and_then(|id| Some((session.frame(id)?, session.mp4_record(id)?)))
    else {
        return super::from_report(slice, super::Raw::inspect_bytes(slice.clone()));
    };
    let (raw, mut tree, error) =
        super::from_report(slice, Sample::inspect_bytes_with(slice.clone(), record));
    let Some(parent) = tree.find_by_path("sample_data").map(|n| n.id) else {
        return (raw, tree, error);
    };
    if frame.kind == FrameKind::Unit && record.status != Mp4DescriptionStatus::Supported {
        return (raw, tree, error);
    }
    let parsed = match frame.codec {
        crate::codecs::OPUS => Some(super::trace(OpusPacket::inspect_bytes(slice.clone()))),
        crate::codecs::AAC => None, // An MP4 AAC access unit does not have an ADTS header.
        _ => {
            // An absent AVC/HEVC configuration must never imply a four-byte length.
            let width = session.sample_nalu_length_size(frame.id).unwrap_or(0);
            super::inspect_video_sample(frame.codec.clone(), slice.clone(), width, parameters)
        }
    };
    if let Some((subtree, codec_error)) = parsed {
        tree.mount_subtree(parent, 0, subtree);
        return (raw, tree, error.or(codec_error));
    }
    (raw, tree, error)
}

fn inspect_frame(session: &AnalysisSession, frame: &MediaFrame) -> Option<InspectView> {
    let backing = ByteBacking::StreamSlice {
        outer_range: frame.byte_range.clone(),
        layer_range: frame.byte_range.clone(),
    };
    inspect_target_bytes(
        session,
        session.mp4_inspect_target(frame),
        &frame.summary,
        backing,
        Some(frame.id),
    )
    .ok()
}

#[derive(WireSchema)]
#[wire(name = "stsd_box")]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(trailing_bytes)]
struct StsdBoxFrame;

impl WireInspect for StsdBoxFrame {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        inspect_child_box_frame(
            c,
            f.box_header,
            f.box_payload,
            f.trailing_bytes,
            "stsd payload",
            SampleDescriptionBox::decode_wire,
        )?;
        Ok(Self)
    }
}

#[derive(WireSchema)]
#[wire(name = "trak_box")]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(trailing_bytes)]
struct TrakBoxFrame;

impl WireInspect for TrakBoxFrame {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        inspect_child_box_frame(
            c,
            f.box_header,
            f.box_payload,
            f.trailing_bytes,
            "trak payload",
            TrackBox::decode_wire,
        )?;
        Ok(Self)
    }
}

fn inspect_child_box_frame<C: ByteCursor, T>(
    c: &mut C,
    header_scope: impl ScopeTarget,
    payload_scope: impl ScopeTarget,
    trailing_field: FieldSpec,
    overflow_label: &'static str,
    decode_body: impl FnOnce(&mut C::Sub) -> Result<T, Mp4FormatError>,
) -> Result<(), Mp4FormatError> {
    let header = c.scope(header_scope, BoxHeader::decode_wire)?;
    let payload_len = match header.payload_size {
        Some(sz) => {
            usize::try_from(sz).map_err(|_| Mp4FormatError::SizeOverflow(overflow_label))?
        }
        None => c.remaining(),
    };
    if c.remaining() < payload_len {
        return Err(Mp4FormatError::BoxTruncated {
            box_type: header.box_type,
            expected: payload_len as u64,
            actual: c.remaining() as u64,
        });
    }
    c.sub_bytes(payload_scope, payload_len, |sub| {
        let _ = decode_body(sub)?;
        if sub.has_remaining() {
            sub.advance(trailing_field, sub.remaining())?;
        }
        Ok(())
    })
}

pub(super) fn inspect_box(
    session: &AnalysisSession,
    backing: &ByteBacking,
    slice: &Bytes,
) -> (Bytes, SyntaxTree, Option<String>) {
    let mut header_reader = ByteReader::from_bytes(slice.clone());
    if let Ok(hdr) = BoxHeader::decode(&mut header_reader) {
        if hdr.box_type == FourCC::STSD {
            return super::from_report(slice, StsdBoxFrame::inspect_bytes(slice.clone()));
        }
        if hdr.box_type == FourCC::TRAK {
            return super::from_report(slice, TrakBoxFrame::inspect_bytes(slice.clone()));
        }
    }
    let strict = Mp4Box::inspect_bytes(slice.clone());
    let (parsed, mut tree, error) = match strict.parsed {
        Ok(parsed) => (parsed, strict.tree, None),
        Err(e) => {
            let error = Some(e.to_string());
            if slice.get(4..8) != Some(b"moov") {
                return (slice.clone(), strict.tree, error);
            }
            let recovered = Mp4Box::inspect_inventory(slice.clone());
            let Ok(parsed) = recovered.parsed else {
                return (slice.clone(), strict.tree, error);
            };
            (parsed, recovered.tree, error)
        }
    };
    if let ByteBacking::StreamSlice { layer_range, .. } = backing {
        match parsed {
            Mp4Box::Mdat(_) => {
                if let Some(data) = tree.nodes.iter().find(|n| n.name() == "data") {
                    let span = data.span.byte_range();
                    let source = layer_range.start + span.start..layer_range.start + span.end;
                    let id = data.id;
                    append_samples(&mut tree, id, session, source);
                }
            }
            Mp4Box::Moov(_) => {
                // Match exact recorded spans, including the descriptor inside esds.
                // Re-selecting a description does not create another copy in moov.
                let mut fields: HashMap<_, _> = tree
                    .nodes
                    .iter()
                    .filter(|n| matches!(n.name(), "codec_config" | "decoder_specific_info"))
                    .map(|n| (n.span.byte_range(), n.id))
                    .collect();
                for frame in session.frames_in_bytes(layer_range.clone()) {
                    let local = frame.byte_range.start - layer_range.start
                        ..frame.byte_range.end - layer_range.start;
                    if frame.kind == FrameKind::Config
                        && let Some(parent) = fields.remove(&local)
                        && let Some(view) = inspect_frame(session, frame)
                    {
                        tree.mount_subtree(parent, local.start as u32, view.tree);
                    }
                }
            }
            _ => {}
        }
    }
    (slice.clone(), tree, error)
}

// One page of sample descriptors, never the full set of access-unit syntax.
// Group boundaries come from the byte index, not decode order or a mean size.
const PAGE: usize = 128;

fn append_samples(
    tree: &mut SyntaxTree,
    parent: NodeId,
    session: &AnalysisSession,
    source: Range<usize>,
) {
    let node = &tree.nodes[parent.index()];
    let depth = node.depth + 1;
    let base = node.span.byte_range().start;
    let mut frames = session.frames_in_bytes(source.clone()).peekable();
    let mut page = Vec::with_capacity(PAGE);
    let mut grouped = false;
    while frames.peek().is_some() {
        page.clear();
        page.extend(frames.by_ref().take(PAGE));
        grouped |= frames.peek().is_some();
        let mut add = |first: &MediaFrame, end: usize, count: Option<usize>| {
            let start = base + (first.byte_range.start - source.start);
            let end = base + (end - source.start);
            let desc = if count.is_some() {
                Samples::F.sample_group
            } else {
                Samples::F.sample
            };
            let meaning = count.map_or_else(|| first.summary.clone(), |n| format!("{n} samples"));
            tree.nodes.push(SyntaxNode {
                id: NodeId(tree.nodes.len() as u32),
                parent: Some(parent),
                depth,
                desc: desc.descriptor(),
                index: Some(first.id.0),
                span: BitSpan::from_byte_range(start, end),
                coding: BitCoding::Group,
                value: SyntaxValue::Group,
                meaning: Some(Cow::Owned(meaning)),
                status: NodeStatus::Ok,
            });
        };
        if grouped {
            add(
                page[0],
                page.last().expect("nonempty page").byte_range.end,
                Some(page.len()),
            );
        } else {
            for sample in &page {
                add(sample, sample.byte_range.end, None);
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct SamplesInBox;
impl analyzer_core::inspect::NodeExpansion for SamplesInBox {
    /// Resolve the actual selected sample even inside an HTTP-mounted box.
    fn sample(&self, view: &InspectView, node: NodeId) -> Option<FrameId> {
        let n = view.tree.get(node)?;
        (n.desc == Samples::F.sample.descriptor()).then_some(FrameId(n.index?))
    }

    fn expandable(&self, view: &InspectView, node: NodeId) -> bool {
        view.tree.get(node).is_some_and(|n| {
            n.coding == BitCoding::Group
                && (n.desc == Samples::F.sample.descriptor()
                    || n.desc == Samples::F.sample_group.descriptor())
        })
    }

    /// Never parse the entire mdat as one access unit. The index and the
    /// enclosing field must identify exactly the same bytes before mounting.
    fn expand(&self, view: &mut InspectView, session: &AnalysisSession, node: NodeId) -> bool {
        if !view.expandable(node) || view.tree.nodes.iter().any(|n| n.parent == Some(node)) {
            return false;
        }
        let local = view.tree.nodes[node.index()].span.byte_range();
        let start = match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => layer_range.start + local.start,
            ByteBacking::Transport { transport_id, .. } => {
                let Some(offset) = session
                    .transport_event(*transport_id)
                    .and_then(|e| e.wire.as_ref())
                    .and_then(|h| h.media_offset(local.start))
                else {
                    return false;
                };
                offset
            }
            _ => return false,
        };
        let source = start..start + local.len();
        if let Some(id) = view.sample_at(node) {
            let Some(frame) = session.frame(id).filter(|f| f.byte_range == source) else {
                return false;
            };
            let Some(child) = inspect_frame(session, frame) else {
                return false;
            };
            view.tree
                .mount_subtree(node, local.start as u32, child.tree)
                .is_some()
        } else {
            let old = view.tree.nodes.len();
            append_samples(&mut view.tree, node, session, source);
            view.tree.nodes.len() > old
        }
    }
}
