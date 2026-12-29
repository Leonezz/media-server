//! Each lane uses the selected record's absolute media byte coordinates.
//! Only verified HTTP payload intersects this axis. Framing stays in the wire
//! view, and each intersection retains its wire address for inspection.
use std::ops::Range;

use analyzer_core::{FrameId, FrameKind, MediaFrame, WirePart};
use rust_i18n::t;

use crate::{
    AppEffect, ByteDomain, ByteProjection, SessionState, SyntaxLayer, SyntaxLayers, TimingField,
};

#[derive(Debug)]
pub struct RecordMap {
    pub frame: FrameId,
    pub range: Range<usize>,
    /// The single byte cursor and full field can identify different sets
    /// of transport records. Both remain in absolute media coordinates.
    pub cursor: Option<usize>,
    pub field_span: Option<Range<usize>>,
    pub lanes: Vec<RecordLane>,
    pub layers: SyntaxLayers,
}

#[derive(Debug)]
pub struct RecordLane {
    pub layer: SyntaxLayer,
    pub label: String,
    pub parts: Vec<RecordPart>,
    pub omitted: usize,
}

/// A segment has a structural identity even at zoom levels where the
/// label does not fit. Keep localization and short labels in the renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordPartKind {
    Wire(&'static WirePart, usize),
    TagHeader,
    MediaHeader,
    Header,
    ScriptData,
    Payload,
    Stored,
    PayloadLength,
    Nalu,
    TruncatedPayload,
    Obu,
    Configuration,
    StartCode,
    Syntax(&'static str),
}

#[derive(Debug)]
pub struct RecordPart {
    pub kind: RecordPartKind,
    pub range: Range<usize>,
    pub field: TimingField,
    pub received_at: Option<usize>,
}

impl RecordPart {
    fn media(kind: RecordPartKind, range: Range<usize>) -> Self {
        let field = TimingField::Media {
            start: range.start,
            end: range.end,
        };
        Self {
            kind,
            range,
            field,
            received_at: None,
        }
    }
}

impl RecordMap {
    /// Keep the original scale and the area surrounding the cursor even for a
    /// highly fragmented record. Missing intervals remain blank.
    const MAX_PARTS: usize = 64;

    pub fn field_overlap(&self, part: &RecordPart) -> Option<Range<usize>> {
        let field = self.field_span.as_ref()?;
        let overlap = field.start.max(part.range.start)..field.end.min(part.range.end);
        (!overlap.is_empty()).then_some(overlap)
    }

    fn lane(&mut self, layer: SyntaxLayer, label: &str, mut parts: Vec<RecordPart>) {
        parts.retain(|p| inside(&self.range, &p.range));
        if parts.is_empty() {
            return;
        }
        let omitted = parts.len().saturating_sub(Self::MAX_PARTS);
        if omitted > 0 {
            let focus = self
                .cursor
                .map_or(0, |cursor| parts.partition_point(|p| p.range.end <= cursor));
            let start = focus.saturating_sub(Self::MAX_PARTS / 2).min(omitted);
            parts = parts.drain(start..start + Self::MAX_PARTS).collect();
        }
        self.layers = self.layers.with(layer, true);
        self.lanes.push(RecordLane {
            layer,
            label: label.to_owned(),
            parts,
            omitted,
        });
    }
}

fn inside(outer: &Range<usize>, inner: &Range<usize>) -> bool {
    !inner.is_empty() && inner.start >= outer.start && inner.end <= outer.end
}

/// Convert both endpoints. A local span cannot cover a hole in the requested
/// domain just because its first byte can be mapped.
fn translate(range: Range<usize>, map: impl Fn(usize) -> Option<usize>) -> Option<Range<usize>> {
    if range.is_empty() {
        return None;
    }
    let out = map(range.start)?..map(range.end - 1)?.checked_add(1)?;
    (out.len() == range.len()).then_some(out)
}

impl SessionState {
    pub fn can_map_record(&self) -> bool {
        self.session.format.layout() != analyzer_core::RecordLayout::Opaque
            && self
                .inspected_frame()
                .and_then(|id| self.session.frame(id))
                .is_some_and(|f| inside(&(0..self.session.source.len()), &f.byte_range))
    }

    fn media_projection(&self) -> Option<ByteProjection> {
        let p = self.project_bytes(self.inspect_view.as_ref()?, Some(ByteDomain::Media));
        (p.domain == ByteDomain::Media).then_some(p)
    }

    pub(super) fn select_media_range(&mut self, range: Range<usize>) -> Vec<AppEffect> {
        // An HTTP packet row can be selected before its syntax is loaded.
        // Opening a split tag switches the local offsets to the assembled tag.
        if let Some(id) = self.selection.selected_node_id
            && self
                .inspect_view
                .as_ref()
                .is_some_and(|view| view.transport_packet(id).is_some())
        {
            self.expand_syntax_node(id);
        }
        let local = |tab: &Self| {
            let p = tab.media_projection()?;
            translate(range.clone(), |b| p.to_local(b))
        };
        // A frame can initially show its first PES without selecting that
        // packet. Pin a clicked fragment to its actual packet and frame.
        let fragmented = self
            .inspected_frame()
            .filter(|&frame| self.session.queries().frame_fragments(frame).is_some());
        if (fragmented.is_none() || self.inspected_packet().is_some())
            && let Some(span) = local(self)
        {
            // Keep a mounted HTTP packet and the selected byte domain intact.
            self.inspect_byte_range(span);
            return vec![];
        }
        let Some(anchor) = self.session.media_byte_anchor(range.start) else {
            return vec![];
        };
        let effects = match (fragmented, anchor) {
            (Some(frame), analyzer_core::EntityAnchor::Packet(packet)) => {
                self.select_packet_frame(packet, frame, false)
            }
            _ => self.select_anchor(anchor, false),
        };
        if let Some(span) = local(self) {
            self.inspect_byte_range(span);
        }
        effects
    }

    pub fn record_map(&self) -> Option<RecordMap> {
        if !self.can_map_record() {
            return None;
        }
        let f = self.session.frame(self.inspected_frame()?)?;
        let projection = self.media_projection();
        let view = self.inspect_view.as_ref();
        let node = view
            .and_then(|view| view.tree.get(self.selection.selected_node_id?))
            .filter(|node| node.span.effective_bits > 0);
        let field_span = node
            .filter(|node| node.parent.is_some())
            .and_then(|node| {
                let p = projection.as_ref()?;
                translate(node.span.byte_range(), |b| p.to_display(b))
            })
            .filter(|span| inside(&f.byte_range, span));
        let cursor = self
            .selection
            .selected_byte_offset
            .or_else(|| Some(node?.span.byte_range().start))
            .and_then(|b| projection.as_ref()?.to_display(b))
            .filter(|b| f.byte_range.contains(b));
        let mut map = RecordMap {
            frame: f.id,
            range: f.byte_range.clone(),
            cursor,
            field_span,
            lanes: vec![],
            layers: SyntaxLayers::NONE,
        };
        let wire = self
            .frame_wire_spans(f)
            .into_iter()
            .filter_map(|part| {
                let wire = self.session.transport_event(part.record)?.wire.as_ref()?;
                let number = wire.chunk_number.unwrap_or(part.record.0 as usize);
                Some(RecordPart {
                    kind: RecordPartKind::Wire(wire.kind, number),
                    field: TimingField::Wire(part.record),
                    range: part.media,
                    received_at: Some(part.wire.start),
                })
            })
            .collect();
        map.lane(
            SyntaxLayer::Transport,
            self.session.wire_protocol().unwrap_or("Transport"),
            wire,
        );
        let mut header_end = None;
        let mut prefixes = vec![];
        // Configuration arrays and damaged samples can have a length field
        // with no indexed NAL body. Preserve any such fields from the trace.
        let trace_lengths = f.kind == FrameKind::Config || f.is_corrupted;
        let header = self
            .session
            .format
            .profile
            .record_syntax
            .and_then(|grammar| grammar.header)
            .map(|spec| spec.descriptor().key);
        if (header.is_some() || trace_lengths)
            && let (Some(view), Some(p)) = (view, projection.as_ref())
        {
            for node in &view.tree.nodes {
                let is_header = header == Some(node.desc.key);
                let is_length = trace_lengths
                    && node.desc.semantics.quantity
                        == Some(wire_codec::FieldQuantity::PayloadBytes);
                if node.span.effective_bits == 0 || !(is_header || is_length) {
                    continue;
                }
                let Some(span) = translate(node.span.byte_range(), |b| p.to_display(b)) else {
                    continue;
                };
                if !inside(&f.byte_range, &span) {
                    continue;
                }
                if is_header
                    && span.start == f.byte_range.start
                    && span.end <= f.payload_range.start
                {
                    header_end = Some(span.end);
                } else if is_length && inside(&f.payload_range, &span) {
                    prefixes.push(RecordPart::media(RecordPartKind::PayloadLength, span));
                }
            }
        }
        if let Some((_, label)) = self.session.enclosing_packet(f) {
            map.lane(
                SyntaxLayer::Container,
                label,
                vec![RecordPart::media(
                    RecordPartKind::Stored,
                    f.byte_range.clone(),
                )],
            );
        }
        if matches!(
            self.session.format.layout(),
            analyzer_core::RecordLayout::Tags | analyzer_core::RecordLayout::Frames
        ) {
            let mut parts = vec![];
            let start = f.byte_range.start;
            let packet = f.packet_ids.first().and_then(|&id| self.session.packet(id));
            let siblings = packet
                .filter(|p| !p.extra_frame_ids.is_empty() && p.byte_range == f.byte_range)
                .into_iter()
                .flat_map(|p| p.all_frame_ids())
                .filter_map(|id| self.session.frame(id))
                .filter(|sibling| {
                    sibling.byte_range == f.byte_range
                        && inside(&f.byte_range, &sibling.payload_range)
                })
                .map(|sibling| sibling.payload_range.clone());
            let mut payloads: Vec<_> = siblings.collect();
            if payloads.is_empty() {
                payloads.push(f.payload_range.clone());
            }
            let first_payload = payloads[0].start;
            if let Some(end) = header_end {
                parts.push(RecordPart::media(RecordPartKind::TagHeader, start..end));
                parts.push(RecordPart::media(
                    RecordPartKind::MediaHeader,
                    end..first_payload,
                ));
            } else {
                parts.push(RecordPart::media(
                    RecordPartKind::Header,
                    start..first_payload,
                ));
            }
            let kind = if f.kind == FrameKind::Script {
                RecordPartKind::ScriptData
            } else {
                RecordPartKind::Payload
            };
            parts.extend(
                payloads
                    .into_iter()
                    .map(|range| RecordPart::media(kind, range)),
            );
            map.lane(
                SyntaxLayer::Container,
                self.session.format.short_label(),
                parts,
            );
        }
        if self.session.format.uses_start_codes()
            || !matches!(f.kind, FrameKind::Script | FrameKind::Signaling)
        {
            map.lane(
                SyntaxLayer::Codec,
                f.codec.short_name(),
                self.coded_parts(f, prefixes),
            );
        }
        if map.lanes.is_empty() {
            map.lane(
                SyntaxLayer::Container,
                &t!("stage_record"),
                vec![RecordPart::media(RecordPartKind::Stored, map.range.clone())],
            );
        }
        Some(map)
    }

    /// The dedicated map can afford a deeper projection than the compact
    /// timing strip. Use only loaded, byte-aligned syntax in the same origin.
    /// Never trigger a decode or infer field boundaries from a codec label.
    pub fn detailed_record_map(&self) -> Option<RecordMap> {
        let mut map = self.record_map()?;
        let (Some(view), Some(projection)) = (&self.inspect_view, self.media_projection()) else {
            return Some(map);
        };
        let mut levels = std::collections::BTreeMap::<u16, Vec<_>>::new();
        for node in &view.tree.nodes {
            let span = node.span;
            if node.parent.is_none()
                || span.effective_bits == 0
                || span.start.bit != 0
                || span.end.bit != 0
                || matches!(node.value, wire_codec::SyntaxValue::OmittedRange { .. })
            {
                continue;
            }
            let local = span.byte_range();
            let ranges = projection.display_ranges(local.clone());
            let [range] = ranges.as_slice() else { continue };
            if range.len() == local.len() && inside(&map.range, range) && range != &map.range {
                levels
                    .entry(node.depth)
                    .or_default()
                    .push((node, range.clone()));
            }
        }
        let base = map.lanes.len();
        for (depth, mut fields) in levels {
            if map.lanes.len() - base == 4 {
                break;
            }
            fields.sort_unstable_by_key(|(node, range)| (range.start, range.end, node.id.0));
            if fields
                .windows(2)
                .any(|pair| pair[0].1.end > pair[1].1.start)
                || map.lanes.iter().any(|lane| {
                    lane.parts
                        .iter()
                        .map(|part| &part.range)
                        .eq(fields.iter().map(|(_, range)| range))
                })
            {
                continue;
            }
            // A depth may straddle a container/codec boundary. Keep the
            // layers independent even if they alternate many times.
            let mut groups = [vec![], vec![], vec![]];
            for (node, range) in fields {
                let layer = Self::syntax_layer_at(view, node.id);
                groups[layer as usize].push((node, range));
            }
            for (layer, group) in SyntaxLayer::ALL.into_iter().zip(groups) {
                if group.is_empty() || map.lanes.len() - base >= 4 {
                    continue;
                }
                let label = group[0]
                    .0
                    .parent
                    .filter(|id| group.iter().all(|(node, _)| node.parent == Some(*id)))
                    .and_then(|id| view.tree.get(id))
                    .map(|n| n.display_name())
                    .unwrap_or_else(|| t!("map_syntax_level", depth = depth));
                let parts = group
                    .into_iter()
                    .map(|(node, range)| {
                        RecordPart::media(RecordPartKind::Syntax(node.name()), range)
                    })
                    .collect();
                map.lane(layer, &label, parts);
            }
        }
        Some(map)
    }

    fn coded_parts(&self, f: &MediaFrame, mut parts: Vec<RecordPart>) -> Vec<RecordPart> {
        let format = self.session.format;
        let annex = format.uses_start_codes() && f.kind != FrameKind::Audio;
        let prefixed = format.layout() == analyzer_core::RecordLayout::Elementary
            && f.kind == FrameKind::Audio
            && f.payload_range.start > f.byte_range.start;
        let data = if annex || prefixed {
            &f.byte_range
        } else {
            &f.payload_range
        };
        if !inside(&f.byte_range, data) {
            return vec![];
        }
        if prefixed {
            return vec![
                RecordPart::media(RecordPartKind::Header, data.start..f.payload_range.start),
                RecordPart::media(RecordPartKind::Payload, f.payload_range.clone()),
            ];
        }
        // A complete prefix can exist even if no payload bytes arrived.
        // The reader owns the shortfall. Damage or an opaque unit alone
        // cannot establish that any bytes are missing.
        let short_tail = self.session.length_shortfall(f.id).map(|(prefix, _)| {
            let tail = prefix.end..data.end;
            parts.push(RecordPart::media(RecordPartKind::PayloadLength, prefix));
            tail
        });
        for id in &f.sub_units {
            let Some(unit) = self.session.sub_unit(*id) else {
                continue;
            };
            // Configuration records can include inner parameter sets on the
            // same lane. Prefer the individual indexed sets, leaving their
            // surrounding bytes labeled as configuration.
            if !inside(data, &unit.byte_range)
                || (unit.byte_range == *data && f.sub_units.len() > 1)
            {
                continue;
            }
            let kind = match self.session.unit_profile(unit.kind).role {
                _ if short_tail.as_ref() == Some(&unit.byte_range) => {
                    RecordPartKind::TruncatedPayload
                }
                analyzer_core::UnitRole::Nal => RecordPartKind::Nalu,
                analyzer_core::UnitRole::Obu => RecordPartKind::Obu,
                _ if f.kind == FrameKind::Config => RecordPartKind::Configuration,
                _ => RecordPartKind::Payload,
            };
            parts.extend(
                self.session
                    .unit_ranges(unit)
                    .iter()
                    .cloned()
                    .map(|range| RecordPart::media(kind, range)),
            );
        }
        parts.sort_by_key(|part| (part.range.start, part.range.end));
        let mut result = Vec::with_capacity(parts.len() + 1);
        let mut cursor = data.start;
        let other = if f.kind == FrameKind::Config {
            RecordPartKind::Configuration
        } else {
            RecordPartKind::Payload
        };
        // A shared packet can contain other samples even when this one is
        // contiguous. Bound prefix gaps to its physical extents first.
        let queries = self.session.queries();
        let spans = queries
            .frame_fragments(f.id)
            .or_else(|| queries.sample_fragments(f.id))
            .unwrap_or_else(|| std::slice::from_ref(data));
        let gap_parts = |kind, gap: Range<usize>| {
            let first = spans.partition_point(|span| span.end <= gap.start);
            spans[first..]
                .iter()
                .take_while(move |span| span.start < gap.end)
                .map(move |span| {
                    RecordPart::media(kind, gap.start.max(span.start)..gap.end.min(span.end))
                })
        };
        // A lazily mounted sample has exactly the same framing before and
        // after expansion, including when HTTP splits a length in two.
        let width = self.session.sample_length_width(f.id).map(usize::from);
        for part in parts {
            if part.range.start < cursor {
                continue;
            }
            if cursor < part.range.start {
                let bytes = cursor..part.range.start;
                let kind = if annex {
                    RecordPartKind::StartCode
                } else if part.kind == RecordPartKind::Nalu && width == Some(bytes.len()) {
                    RecordPartKind::PayloadLength
                } else {
                    other
                };
                result.extend(gap_parts(kind, bytes));
            }
            cursor = part.range.end;
            result.push(part);
        }
        if cursor < data.end {
            result.extend(gap_parts(other, cursor..data.end));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnalysisView, AppCommand, WorkspaceEngine};
    use analyzer_inputs::{ByteSource, EntityAnchor, demo};

    #[test]
    fn aggregate_shows_each_payload_but_only_the_selected_samples_analysis() {
        use crate::{StageDataKind, project_stage_data};
        use analyzer_playback::AudioOrigin;

        let sample = include_bytes!("../../../../codec/ac3/tests/surround.ac3");
        let mut data = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
        let len = (5 + 2 * sample.len()) as u32;
        data.push(8);
        data.extend_from_slice(&len.to_be_bytes()[1..]);
        data.extend_from_slice(&[0; 7]);
        data.extend_from_slice(b"\x91ac-3");
        let start = data.len();
        data.extend_from_slice(sample);
        let split = data.len();
        data.extend_from_slice(sample);
        let end = data.len();
        data.extend_from_slice(&(len + 11).to_be_bytes());

        let source = analyzer_inputs::Inputs::from_bytes("audio.flv", data.into(), None).unwrap();
        let id = FrameId(1);
        let anchor = EntityAnchor::Frame(id);
        let StageDataKind::Audio { params, .. } =
            project_stage_data(Default::default(), &source, anchor)
        else {
            panic!("missing audio stage")
        };
        assert_eq!(params.byte_len, sample.len());
        assert_eq!(
            (params.channels, params.sample_rate),
            (Some(6), Some(48_000))
        );
        assert_eq!(
            (params.approx_kbps, params.duration_us),
            (Some(96), Some(32_000))
        );
        let (mut engine, _) = WorkspaceEngine::new(vec![("case".into(), None, source)]);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor,
        });
        let map = engine.active_tab().record_map().unwrap();
        let payloads = |layer| {
            map.lanes
                .iter()
                .filter(|lane| lane.layer == layer)
                .flat_map(|lane| &lane.parts)
                .filter(|part| part.kind == RecordPartKind::Payload)
                .map(|part| part.range.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            payloads(SyntaxLayer::Container),
            vec![start..split, split..end]
        );
        assert_eq!(payloads(SyntaxLayer::Codec), vec![split..end]);
        let jump = |at: usize| {
            AppCommand::RevealAudioSource(AudioOrigin {
                frame_id: id,
                bits: at as u64 * 8 + 1..at as u64 * 8 + 4,
            })
        };
        let before = engine.active_tab().selection.selected_byte_offset;
        for outside in [start - 1, start, split - 1, end] {
            engine.reduce(jump(outside));
            assert_eq!(engine.active_tab().selection.selected_byte_offset, before);
        }
        engine.reduce(jump(split + 3));
        assert_eq!(
            engine.active_tab().record_map().unwrap().cursor,
            Some(split + 3)
        );
    }

    #[test]
    fn detail_levels_are_distinct_nonoverlapping_and_keep_the_media_cursor() {
        let source = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("example".into(), None, source)]);
        let mut deepest = 0;
        for i in 0..engine.active_tab().session.frames.len() {
            let frame = FrameId(i as u32);
            engine.reduce(AppCommand::OpenInView {
                view: AnalysisView::Timing,
                anchor: EntityAnchor::Frame(frame),
            });
            let tab = engine.active_tab();
            let base = tab.record_map().unwrap().lanes.len();
            let detail = tab.detailed_record_map().unwrap();
            assert!(detail.lanes.len() <= base + 4);
            deepest = deepest.max(detail.lanes.len() - base);
            for lane in &detail.lanes[base..] {
                assert!(
                    lane.parts
                        .windows(2)
                        .all(|pair| pair[0].range.end <= pair[1].range.start)
                );
                for part in &lane.parts {
                    assert!(matches!(part.kind, RecordPartKind::Syntax(_)));
                    assert!(inside(&detail.range, &part.range));
                    engine.reduce(AppCommand::SelectTimingField {
                        frame,
                        field: part.field,
                    });
                    assert_eq!(
                        engine.active_tab().record_map().unwrap().cursor,
                        Some(part.range.start)
                    );
                }
            }
        }
        assert!(deepest >= 2);
    }

    #[test]
    fn a_prefix_with_no_payload_is_visible_before_any_tree_is_mounted() {
        let bytes = b"FLV\x01\x01\0\0\0\x09\0\0\0\0\
                      \x09\0\0\x09\0\0\0\0\0\0\0\
                      \x27\x01\0\0\0\0\0\0\x05\0\0\0\x14";
        let source =
            analyzer_inputs::Inputs::from_bytes("empty-tail.flv", bytes.as_slice().into(), None)
                .unwrap();
        let (engine, _) = WorkspaceEngine::new(vec![("example".into(), None, source)]);
        let tab = engine.active_tab();
        let frame = &tab.session.frames[0];
        let parts = tab.coded_parts(frame, Vec::new());
        assert!(frame.sub_units.is_empty());
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].kind, RecordPartKind::PayloadLength);
        assert_eq!(parts[0].range, frame.payload_range);
    }

    #[test]
    fn every_stored_part_remains_addressable_in_a_mounted_or_plain_record() {
        let source = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let n = source.frames.len();
        let (mut engine, _) = WorkspaceEngine::new(vec![("example".into(), None, source)]);
        for i in 0..n {
            let frame = FrameId(i as u32);
            engine.reduce(AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor: EntityAnchor::Frame(frame),
            });
            let map = engine.active_tab().record_map().unwrap();
            assert!(!map.range.is_empty());
            for row in &map.lanes {
                assert_eq!(row.omitted, 0);
                assert!(
                    row.parts
                        .windows(2)
                        .all(|p| p[0].range.end <= p[1].range.start)
                );
                for part in &row.parts {
                    assert!(inside(&map.range, &part.range));
                    engine.reduce(AppCommand::SelectTimingField {
                        frame,
                        field: part.field,
                    });
                    let tab = engine.active_tab();
                    assert_eq!(tab.inspected_frame(), Some(frame), "{frame:?} {part:?}");
                    assert_eq!(
                        tab.record_map().unwrap().cursor,
                        Some(part.range.start),
                        "{frame:?} {part:?}"
                    );
                }
            }
        }
    }

    fn ps_codec_parts(bytes: Vec<u8>, frame: FrameId) -> Vec<(RecordPartKind, Range<usize>)> {
        let source = analyzer_inputs::Inputs::from_source(
            ByteSource::from_bytes("one-pes.ps", bytes.into()),
            analyzer_inputs::formats::MPEG_PS,
        )
        .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("single".into(), None, source)]);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::Frame(frame),
        });
        let map = engine.active_tab().record_map().unwrap();
        map.lanes
            .iter()
            .find(|lane| lane.layer == SyntaxLayer::Codec)
            .unwrap()
            .parts
            .iter()
            .map(|part| (part.kind, part.range.clone()))
            .collect()
    }

    #[test]
    fn single_pes_video_prefix_excludes_the_pes_header() {
        // PSM, then E0 with one H.264 IDR and its three-byte prefix.
        let bytes = vec![
            0, 0, 1, 0xbc, 0, 18, 0xe0, 0xff, 0, 0, 0, 8, 0x1b, 0xe0, 0, 0, 0x1b, 0xe1, 0, 0, 0xfb,
            0x69, 0x9a, 0xc9, 0, 0, 1, 0xe0, 0, 14, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1, 0, 0, 1, 0x65,
            0x88, 0x84,
        ];
        assert_eq!(
            ps_codec_parts(bytes, FrameId(0)),
            [
                (RecordPartKind::StartCode, 38..41),
                (RecordPartKind::Nalu, 41..44),
            ]
        );
    }

    #[test]
    fn single_pes_audio_excludes_the_adts_header_and_neighboring_sample() {
        // Derived ASC, then two identical two-byte samples in a shared PES.
        let mut bytes = vec![0, 0, 1, 0xc0, 0, 26, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1];
        bytes.extend([0xff, 0xf1, 0x4c, 0x80, 1, 0x3f, 0xfc, 0xaa, 0xbb].repeat(2));
        for (frame, expected) in [(FrameId(1), 21..23), (FrameId(2), 30..32)] {
            assert_eq!(
                ps_codec_parts(bytes.clone(), frame),
                [(RecordPartKind::Payload, expected)]
            );
        }
    }

    #[test]
    fn interleaved_pes_map_selects_only_the_physical_prefix_and_nal_fragments() {
        use RecordPartKind::{Nalu, StartCode};
        use analyzer_core::PacketId;

        // PSM and four interleaved PES. E1 splits the start code, E0 splits
        // the NAL itself. Each hole contains PES headers and the other SID.
        let bytes = vec![
            0, 0, 1, 0xbc, 0, 18, 0xe0, 0xff, 0, 0, 0, 8, 0x1b, 0xe0, 0, 0, 0x1b, 0xe1, 0, 0, 0xfb,
            0x69, 0x9a, 0xc9, 0, 0, 1, 0xe1, 0, 10, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1, 0, 0, 0, 0, 1,
            0xe0, 0, 12, 0x80, 0x80, 5, 0x21, 0, 1, 0x46, 0x51, 0, 0, 1, 0x65, 0, 0, 1, 0xe1, 0,
            12, 0x80, 0x80, 5, 0x21, 0, 1, 0, 1, 1, 0x65, 0x88, 0x84, 0, 0, 1, 0xe0, 0, 10, 0x80,
            0x80, 5, 0x21, 0, 1, 0x46, 0x51, 0x90, 0x81,
        ];
        let source = analyzer_inputs::Inputs::from_source(
            ByteSource::from_bytes("interleaved.ps", bytes.into()),
            analyzer_inputs::formats::MPEG_PS,
        )
        .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("interleaved".into(), None, source)]);
        for (frame, expected) in [
            (
                FrameId(0),
                [
                    (StartCode, 38..40, 1),
                    (StartCode, 72..73, 3),
                    (Nalu, 73..76, 3),
                ],
            ),
            (
                FrameId(1),
                [(StartCode, 54..57, 2), (Nalu, 57..58, 2), (Nalu, 90..92, 4)],
            ),
        ] {
            engine.reduce(AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor: EntityAnchor::Frame(frame),
            });
            let map = engine.active_tab().record_map().unwrap();
            let lane = map
                .lanes
                .iter()
                .find(|row| row.layer == SyntaxLayer::Codec)
                .unwrap();
            assert_eq!(lane.parts.len(), expected.len(), "{lane:?}");
            for (part, (kind, range, packet)) in lane.parts.iter().zip(expected) {
                assert_eq!((part.kind, &part.range), (kind, &range));
                engine.reduce(AppCommand::SelectTimingField {
                    frame,
                    field: part.field,
                });
                let tab = engine.active_tab();
                assert_eq!(tab.inspected_frame(), Some(frame));
                assert_eq!(tab.inspected_packet(), Some(PacketId(packet)));
                assert_eq!(tab.record_map().unwrap().cursor, Some(range.start));
            }
        }

        // A reassembled NAL is inspected in local coordinates. Its second
        // fragment must open the later PES, and Back must restore the NAL.
        let frame = FrameId(1);
        let unit = engine.active_tab().session.sub_units_of(frame)[0].id;
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::SubUnit(unit),
        });
        let before = engine.active_tab().current_position();
        let map = engine.active_tab().record_map().unwrap();
        let fragment = map
            .lanes
            .iter()
            .flat_map(|row| &row.parts)
            .find(|part| part.range == (90..92))
            .unwrap();
        engine.reduce(AppCommand::SelectTimingField {
            frame,
            field: fragment.field,
        });
        assert_eq!(engine.active_tab().inspected_packet(), Some(PacketId(4)));
        assert_eq!(engine.active_tab().record_map().unwrap().cursor, Some(90));
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), before);
    }

    #[test]
    fn a_multi_slice_annex_b_picture_can_open_the_second_packet_at_its_start_code() {
        // Two libx264 IDR slices with unlike prefix lengths.
        let bytes = vec![
            0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0,
            0x3c, 0x0f, 0x12, 0x26, 0xa0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 0, 1, 0x65, 0x88,
            0x84, 0x3a, 0x26, 0x28, 0, 9, 2, 0xc9, 0xe0, 0, 0, 1, 0x65, 0x62, 0x21, 0x0e, 0x89,
            0x8a, 0, 2, 0x40, 0xb2, 0x78,
        ];
        let source = analyzer_inputs::Inputs::from_source(
            ByteSource::from_bytes("slices", bytes.into()),
            analyzer_inputs::formats::AVC_ANNEX_B,
        )
        .unwrap();
        let frame = source
            .frames
            .iter()
            .find(|f| f.packet_ids.len() == 2)
            .unwrap();
        let second = frame.packet_ids[1];
        let frame = frame.id;
        let (mut engine, _) = WorkspaceEngine::new(vec![("slices".into(), None, source)]);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::Frame(frame),
        });
        let before = engine.active_tab().current_position();
        let map = engine.active_tab().record_map().unwrap();
        assert_eq!(map.lanes.len(), 1);
        let parts = &map.lanes[0].parts;
        assert_eq!(
            parts.iter().map(|p| p.range.len()).collect::<Vec<_>>(),
            [4, 11, 3, 11]
        );
        engine.reduce(AppCommand::SelectTimingField {
            frame,
            field: parts[2].field,
        });
        let tab = engine.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(tab.inspected_frame(), Some(frame));
        assert_eq!(tab.inspected_packet(), Some(second));
        assert_eq!(
            view.tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap()
                .name(),
            "start_code"
        );
        assert_eq!(tab.record_map().unwrap().cursor, Some(parts[2].range.start));
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), before);
    }

    #[test]
    fn capping_the_control_count_preserves_absolute_offsets_near_the_last_byte() {
        let mut map = RecordMap {
            frame: FrameId(1),
            range: 32..232,
            cursor: Some(231),
            field_span: None,
            lanes: vec![],
            layers: SyntaxLayers::NONE,
        };
        map.lane(
            SyntaxLayer::Codec,
            "AV1",
            (32..232)
                .map(|i| RecordPart::media(RecordPartKind::Obu, i..i + 1))
                .collect(),
        );
        let lane = &map.lanes[0];
        assert_eq!(lane.parts.len(), 64);
        assert_eq!(lane.omitted, 136);
        assert_eq!(lane.parts[0].range, 168..169);
        assert_eq!(lane.parts.last().unwrap().range, 231..232);
        assert_eq!(map.range, 32..232);
    }
}
