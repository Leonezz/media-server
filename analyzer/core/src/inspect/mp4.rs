//! An MP4 box owns its wire syntax. The session index supplies the sample
//! boundaries from stbl / trun, which cannot be read from mdat in isolation.
use std::{borrow::Cow, collections::HashMap, ops::Range};

use codec_opus::packet::OpusPacket;
use mp4_formats::mp4_box::Mp4Box;
use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCoding, BitSpan, ByteCursor, NodeId, NodeStatus, StructSchema, SyntaxNode, SyntaxTree,
    SyntaxValue, WireCodecError, WireInspect, WireInspectWith, WireSchema,
};

use super::{InspectView, VideoParameters, inspect_target_bytes};
use crate::{
    AnalysisSession, ByteBacking, CodecKind, FrameId, FrameKind, MediaFrame, ingest::mp4::Mp4Record,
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
        return super::from_report(slice, super::framing::Raw::inspect_bytes(slice.clone()));
    };
    let (raw, mut tree, error) =
        super::from_report(slice, Sample::inspect_bytes_with(slice.clone(), record));
    let Some(parent) = tree.find_by_path("sample_data").map(|n| n.id) else {
        return (raw, tree, error);
    };
    let parsed = match frame.codec {
        CodecKind::Opus => Some(super::trace(OpusPacket::inspect_bytes(slice.clone()))),
        CodecKind::Aac => None, // An MP4 AAC access unit does not have an ADTS header.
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

pub(super) fn inspect_box(
    session: &AnalysisSession,
    backing: &ByteBacking,
    slice: &Bytes,
) -> (Bytes, SyntaxTree, Option<String>) {
    let report = Mp4Box::inspect_bytes(slice.clone());
    let mut tree = report.tree;
    let parsed = match report.parsed {
        Err(e) => return (slice.clone(), tree, Some(e.to_string())),
        Ok(parsed) => parsed,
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
    (slice.clone(), tree, None)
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

impl InspectView {
    /// Resolve the actual selected sample even inside an HTTP-mounted box.
    pub fn mp4_sample(&self, node: NodeId) -> Option<FrameId> {
        let n = self.tree.get(node)?;
        (n.desc == Samples::F.sample.descriptor()).then_some(FrameId(n.index?))
    }

    pub fn expandable_mp4(&self, node: NodeId) -> bool {
        self.tree.get(node).is_some_and(|n| {
            n.coding == BitCoding::Group
                && (n.desc == Samples::F.sample.descriptor()
                    || n.desc == Samples::F.sample_group.descriptor())
        })
    }

    /// Never parse the entire mdat as one access unit. The index and the
    /// enclosing field must identify exactly the same bytes before mounting.
    pub fn expand_mp4(&mut self, session: &AnalysisSession, node: NodeId) -> bool {
        if self.source != session.source_id
            || !self.expandable_mp4(node)
            || self.tree.nodes.iter().any(|n| n.parent == Some(node))
        {
            return false;
        }
        let local = self.tree.nodes[node.index()].span.byte_range();
        let start = match &self.backing {
            ByteBacking::StreamSlice { layer_range, .. } => layer_range.start + local.start,
            ByteBacking::Http { transport_id, .. } => {
                let Some(offset) = session
                    .transport_event(*transport_id)
                    .and_then(|e| e.http.as_ref())
                    .and_then(|h| h.media_offset(local.start))
                else {
                    return false;
                };
                offset
            }
            _ => return false,
        };
        let source = start..start + local.len();
        if let Some(id) = self.mp4_sample(node) {
            let Some(frame) = session.frame(id).filter(|f| f.byte_range == source) else {
                return false;
            };
            let Some(view) = inspect_frame(session, frame) else {
                return false;
            };
            self.tree
                .mount_subtree(node, local.start as u32, view.tree)
                .is_some()
        } else {
            let old = self.tree.nodes.len();
            append_samples(&mut self.tree, node, session, source);
            self.tree.nodes.len() > old
        }
    }
}
