//! An MP4 box owns its wire syntax. The session index supplies the sample
//! boundaries from stbl / trun, which cannot be read from mdat in isolation.
use std::{borrow::Cow, collections::HashMap, ops::Range};

use codec_opus::packet::OpusPacket;
use mp4_formats::{
    boxes::{SampleDescriptionBox, TrackBox},
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::BoxHeader,
    inspect::{self as mp4_inspect, PathExpandError, TableQueryError},
    mp4_box::Mp4Box,
};
use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCoding, BitSpan, ByteCursor, ByteReader, FieldSpec, NodeId, NodeStatus, ScopeTarget,
    StructSchema, SyntaxNode, SyntaxTree, SyntaxValue, WireCodecError, WireDecode, WireInspect,
    WireInspectWith, WireSchema,
};

use yams_diagnostics::{Diagnostic, Reason, reason};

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
        let Some(n) = self.tree.get(node) else {
            return false;
        };
        if matches!(n.value, SyntaxValue::OmittedRange { .. }) {
            return mp4_inspect::can_expand_omitted_range(&self.tree, &self.raw_bytes, node);
        }
        n.coding == BitCoding::Group
            && (n.desc == Samples::F.sample.descriptor()
                || n.desc == Samples::F.sample_group.descriptor())
    }

    /// Expand one omitted table range or `mdat` sample node.
    ///
    /// Returns `Ok(false)` when the node is not expandable here. Never parse the entire mdat
    /// as one access unit: the index and the enclosing field must identify the same bytes.
    pub fn expand_mp4(
        &mut self,
        session: &AnalysisSession,
        node: NodeId,
    ) -> Result<bool, Mp4ExpandError> {
        if self.source != session.source_id {
            return Err(Mp4ExpandError::SourceMismatch);
        }
        if self
            .tree
            .get(node)
            .is_some_and(|n| matches!(n.value, SyntaxValue::OmittedRange { .. }))
        {
            mp4_inspect::expand_omitted_range(
                &mut self.tree,
                &self.raw_bytes,
                node,
                mp4_inspect::DEFAULT_PAGE_SIZE,
            )?;
            return Ok(true);
        }
        Ok(self.expand_mp4_sample(session, node))
    }

    fn expand_mp4_sample(&mut self, session: &AnalysisSession, node: NodeId) -> bool {
        if !self.expandable_mp4(node) || self.tree.nodes.iter().any(|n| n.parent == Some(node)) {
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

    /// Unexpanded `mdat` sample groups or samples matching `matches`, deepest last.
    fn pending_sample_node(&self, matches: impl Fn(&SyntaxNode) -> bool) -> Option<NodeId> {
        self.tree
            .nodes
            .iter()
            .rev()
            .find(|n| {
                !matches!(n.value, SyntaxValue::OmittedRange { .. })
                    && self.expandable_mp4(n.id)
                    && !self.tree.nodes.iter().any(|c| c.parent == Some(n.id))
                    && matches(n)
            })
            .map(|n| n.id)
    }

    fn sample_path_matches(&self, n: &SyntaxNode, path: &str) -> bool {
        path.strip_prefix(&self.tree.node_path(n.id))
            .is_some_and(|rest| rest.starts_with('.'))
    }

    /// True if `byte_offset` falls inside an unexpanded MP4 table range or sample group.
    pub fn can_expand_mp4_byte(&self, byte_offset: usize) -> bool {
        mp4_inspect::can_expand_omitted_ranges_for_byte(&self.tree, &self.raw_bytes, byte_offset)
            || self
                .pending_sample_node(|n| n.span.byte_range().contains(&byte_offset))
                .is_some()
    }

    /// True if `path` names table entries or a sample that still need expansion.
    pub fn can_expand_mp4_path(&self, path: &str) -> bool {
        mp4_inspect::can_expand_omitted_ranges_for_path(&self.tree, path)
            || self
                .pending_sample_node(|n| self.sample_path_matches(n, path))
                .is_some()
    }

    /// The MP4 table box scope owning `node`, skipping omitted-range wrappers.
    pub fn mp4_table_scope(&self, node: NodeId) -> Option<NodeId> {
        mp4_inspect::table_scope_of(&self.tree, node)
    }

    /// False when `path` names entries of more than one table (e.g. omits `tracks[k]`), so a
    /// suffix match on it would pick an arbitrary track.
    pub fn mp4_path_unambiguous(&self, path: &str) -> bool {
        !matches!(
            mp4_inspect::resolve_table_query(&self.tree, path),
            Err(TableQueryError::Ambiguous { .. })
        )
    }

    /// Drill through nested table ranges or `mdat` sample groups covering `byte_offset`.
    pub fn expand_mp4_byte(
        &mut self,
        session: &AnalysisSession,
        byte_offset: usize,
    ) -> Result<bool, Mp4ExpandError> {
        if self.source != session.source_id {
            return Err(Mp4ExpandError::SourceMismatch);
        }
        let mut expanded = mp4_inspect::expand_omitted_ranges_for_byte(
            &mut self.tree,
            &self.raw_bytes,
            byte_offset,
            mp4_inspect::DEFAULT_PAGE_SIZE,
        )?;
        for _ in 0..8 {
            let Some(node) =
                self.pending_sample_node(|n| n.span.byte_range().contains(&byte_offset))
            else {
                break;
            };
            if !self.expand_mp4_sample(session, node) {
                break;
            }
            expanded = true;
        }
        Ok(expanded)
    }

    /// Materialize everything `path` names, then confirm it exists.
    ///
    /// Table entry queries must resolve to exactly one table and every requested entry
    /// (and trailing field) must be materialized afterwards. Other paths are materialized by
    /// expanding `mdat` samples and must then resolve to a concrete node.
    pub fn expand_mp4_path(
        &mut self,
        session: &AnalysisSession,
        path: &str,
    ) -> Result<(), Mp4ExpandError> {
        if self.source != session.source_id {
            return Err(Mp4ExpandError::SourceMismatch);
        }
        match mp4_inspect::expand_omitted_ranges_for_path(
            &mut self.tree,
            &self.raw_bytes,
            path,
            mp4_inspect::DEFAULT_PAGE_SIZE,
        ) {
            Ok(_) => return Ok(()),
            Err(PathExpandError::Query(TableQueryError::NotATableQuery)) => {}
            Err(err) => return Err(err.into()),
        }
        for _ in 0..8 {
            let Some(node) = self.pending_sample_node(|n| self.sample_path_matches(n, path)) else {
                break;
            };
            if !self.expand_mp4_sample(session, node) {
                break;
            }
        }
        match self.tree.find_by_path(path) {
            Some(n) if !matches!(n.value, SyntaxValue::OmittedRange { .. }) => Ok(()),
            _ => Err(Mp4ExpandError::NoMatch),
        }
    }
}

/// Why an MP4 inspection view could not materialize a requested node, byte or path.
#[derive(Debug, thiserror::Error)]
pub enum Mp4ExpandError {
    #[error("inspection view belongs to another source")]
    SourceMismatch,
    #[error("could not expand omitted table range: {0}")]
    Range(#[from] mp4_inspect::ExpandError),
    #[error("could not expand table path: {0}")]
    Path(#[from] PathExpandError),
    #[error("path does not name a field in this box")]
    NoMatch,
}

impl Diagnostic for Mp4ExpandError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::SourceMismatch => Some(reason!("analyzer.mp4.source_mismatch")),
            Self::Range(err) => err.diagnostic(),
            Self::Path(err) => err.diagnostic(),
            Self::NoMatch => Some(reason!("analyzer.mp4.no_match")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use mp4_formats::{
        boxes::{
            AudioSampleEntryHeader, AvcSampleEntryKind, ChunkOffsetBox, CompositionOffsetBox,
            CttsEntries, CttsEntryV1, FileTypeBox, HandlerBox, MediaBox, MediaDataBox,
            MediaHeaderBox, MediaInformationBox, MovieBox, MovieHeaderBox, SampleDescriptionBox,
            SampleEntry, SampleSizeBox, SampleSizeMode, SampleTableBox, SampleToChunkBox,
            StscEntry, SttsEntry, TimeToSampleBox, TrackBox, TrackHeaderBox,
            VisualSampleEntryHeader, VisualSampleExtensions,
        },
        descriptors::EsdsBox,
        fourcc::FourCC,
        header::{FullBoxHeader, encode_box},
    };
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    use super::*;
    use crate::{EntityAnchor, PacketId, inspect::format_syntax_tree_text, inspect_lineage_node};

    fn build_three_track_large_ctts_mp4(ctts_count: usize) -> (Bytes, usize) {
        let ftyp = encode_box(
            FourCC::FTYP,
            &FileTypeBox {
                major_brand: FourCC::ISOM,
                minor_version: 512,
                compatible_brands: vec![FourCC::ISOM],
            },
        )
        .unwrap();
        let make_audio = |track_id: u32| TrackBox {
            tkhd: TrackHeaderBox::default_audio(track_id, 2000),
            tref: None,
            edts: None,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    timescale: NonZeroU32::new(48_000).unwrap(),
                    duration: 96_000,
                    ..Default::default()
                },
                hdlr: HandlerBox::audio("SoundHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: SampleTableBox {
                        stsd: SampleDescriptionBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![SampleEntry::Mp4a {
                                audio: AudioSampleEntryHeader::new(2, 48_000),
                                esds: EsdsBox::from_aac_audio_specific_config(
                                    track_id as u16,
                                    Bytes::from_static(&[0x11, 0x90]),
                                    128_000,
                                ),
                                btrt: None,
                                chnl: None,
                            }],
                        },
                        stts: TimeToSampleBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![SttsEntry {
                                sample_count: 1,
                                sample_delta: 1024,
                            }],
                        },
                        ctts: None,
                        stsc: SampleToChunkBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![StscEntry {
                                first_chunk: NonZeroU32::new(1).unwrap(),
                                samples_per_chunk: 1,
                                sample_description_index: NonZeroU32::new(1).unwrap(),
                            }],
                        },
                        stsz: SampleSizeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            mode: SampleSizeMode::Uniform {
                                sample_size: NonZeroU32::new(4).unwrap(),
                                sample_count: 1,
                            },
                        },
                        stco: ChunkOffsetBox {
                            full_header: FullBoxHeader::new(0, 0),
                            offsets: vec![0],
                        },
                        stss: None,
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                    },
                },
            },
            udta: None,
            meta: None,
        };
        let mut moov = MovieBox {
            mvhd: MovieHeaderBox {
                duration: 2000,
                next_track_id: 4,
                ..Default::default()
            },
            tracks: vec![
                TrackBox {
                    tkhd: TrackHeaderBox::default_video(1, 1280, 720, 2000),
                    tref: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(30_000).unwrap(),
                            duration: 60_000,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::video("VideoHandler"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: SampleTableBox {
                                stsd: SampleDescriptionBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SampleEntry::Avc {
                                        kind: AvcSampleEntryKind::Avc1,
                                        visual: VisualSampleEntryHeader::new(1280, 720),
                                        avcc: Bytes::from_static(&[1, 100, 0, 31, 0xff]),
                                        pasp: None,
                                        btrt: None,
                                        visual_ext: VisualSampleExtensions::default(),
                                    }],
                                },
                                stts: TimeToSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SttsEntry {
                                        sample_count: ctts_count as u32,
                                        sample_delta: 1000,
                                    }],
                                },
                                ctts: Some(CompositionOffsetBox {
                                    full_header: FullBoxHeader::new(1, 0),
                                    entries: CttsEntries::V1(
                                        (0..ctts_count)
                                            .map(|i| CttsEntryV1 {
                                                sample_count: 1,
                                                sample_offset: if i == ctts_count - 1 {
                                                    -777
                                                } else {
                                                    i as i32
                                                },
                                            })
                                            .collect(),
                                    ),
                                }),
                                stsc: SampleToChunkBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![StscEntry {
                                        first_chunk: NonZeroU32::new(1).unwrap(),
                                        samples_per_chunk: ctts_count as u32,
                                        sample_description_index: NonZeroU32::new(1).unwrap(),
                                    }],
                                },
                                stsz: SampleSizeBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    mode: SampleSizeMode::Uniform {
                                        sample_size: NonZeroU32::new(4).unwrap(),
                                        sample_count: ctts_count as u32,
                                    },
                                },
                                stco: ChunkOffsetBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    offsets: vec![0],
                                },
                                stss: None,
                                sdtp: None,
                                sbgp: Vec::new(),
                                sgpd: Vec::new(),
                            },
                        },
                    },
                    udta: None,
                    meta: None,
                },
                make_audio(2),
                make_audio(3),
            ],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let moov_len = encode_box(FourCC::MOOV, &moov).unwrap().len();
        let mdat_payload_offset = (ftyp.len() + moov_len + 8) as u64;
        for track in &mut moov.tracks {
            track.mdia.minf.stbl.stco.offsets = vec![mdat_payload_offset];
        }
        let moov_bytes = encode_box(FourCC::MOOV, &moov).unwrap();
        assert_eq!(moov_bytes.len(), moov_len);
        let probe = Mp4Box::inspect_bytes(moov_bytes.clone());
        let last_offset_byte = probe
            .tree
            .find_by_path(&format!("ctts.entries[64..{ctts_count}]"))
            .unwrap()
            .span
            .byte_range()
            .end
            - 2;
        let mdat = encode_box(
            FourCC::MDAT,
            &MediaDataBox {
                data: Bytes::from(vec![0u8; ctts_count * 4]),
            },
        )
        .unwrap();
        let mut out = Vec::with_capacity(ftyp.len() + moov_bytes.len() + mdat.len());
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov_bytes);
        out.extend_from_slice(&mdat);
        (Bytes::from(out), last_offset_byte)
    }

    #[test]
    fn large_ctts_moov_shows_all_three_tracks_partial_coverage_and_expands_lazily() {
        let (mp4_bytes, last_offset_byte) = build_three_track_large_ctts_mp4(16_243);
        let session = AnalysisSession::from_bytes("large_ctts.mp4", mp4_bytes, None).unwrap();
        let moov_packet = session
            .packets
            .iter()
            .find(|p| p.summary.contains("moov"))
            .map(|p| p.id)
            .unwrap_or(PacketId(1));
        let stack = session.resolve_lineage(EntityAnchor::Packet(moov_packet));
        let mut view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();

        assert_eq!(view.error_message, None);
        assert!(!view.tree.output_budget_exhausted);
        assert!(view.tree.is_partial());
        assert_eq!(
            view.tree
                .nodes
                .iter()
                .filter(|n| n.name() == "tracks")
                .count(),
            3
        );
        let text = format_syntax_tree_text(&view.tree);
        assert!(text.contains("Coverage: partial"), "{text}");
        assert!(!text.contains("media corruption"), "{text}");

        // Expand final entry via logical path.
        view.expand_mp4_path(&session, "ctts.entries[16242]")
            .unwrap();
        let entry = view
            .tree
            .find_by_path("ctts.entries[16242].sample_offset")
            .unwrap();
        assert_eq!(entry.value, SyntaxValue::Int(-777));
        assert!(entry.span.byte_range().contains(&last_offset_byte));

        // Fresh view: expand via byte offset drill-down.
        let mut by_byte = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert!(by_byte.expand_mp4_byte(&session, last_offset_byte).unwrap());
        let BitHit::Node(hit_id) = by_byte
            .tree
            .node_at_bit(BitPos::from_byte(last_offset_byte))
        else {
            panic!("expected hit on final ctts sample_offset");
        };
        assert_eq!(
            by_byte.tree.get(hit_id).unwrap().value,
            SyntaxValue::Int(-777)
        );
    }
}
