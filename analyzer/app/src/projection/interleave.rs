//! A small source-order window shared by Timing and the layer map. Its
//! columns are actual records (including configuration and script data),
//! so sorting a clock or filtering the list cannot alter their provenance.
use std::borrow::Cow;

use analyzer_core::{
    EntityAnchor, FrameId, FrameKind, InputFormat, MediaFrame, PacketId, TrackKind, TransportId,
    WireSegment,
};
use rust_i18n::t;

use crate::{
    AppEffect, ByteDomain, InspectorDataMode, InspectorTab, SessionState, SyntaxLayer,
    SyntaxLayers, TimingPoint, TransportView, frame_badge,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingField {
    Wire(TransportId),
    Packet(PacketId),
    Media { start: usize, end: usize },
    Container,
    Codec,
    Decode,
    Presentation,
}

#[derive(Clone, Debug)]
pub struct TransportPart {
    pub field: TimingField,
    pub number: usize,
    pub description: String,
}

#[derive(Clone, Debug)]
pub struct InterleavedRecord {
    pub point: TimingPoint,
    pub transport: Vec<TransportPart>,
    pub tag: Option<Cow<'static, str>>,
    pub coding: Option<String>,
    pub kind: FrameKind,
    pub badge: &'static str,
    pub visible: bool,
}

#[derive(Clone, Debug)]
pub struct InterleaveWindow {
    pub records: Vec<InterleavedRecord>,
    pub selected: Option<usize>,
    pub layers: SyntaxLayers,
    pub transport: Cow<'static, str>,
    pub container: &'static str,
}

impl SessionState {
    pub fn frame_wire_spans(&self, frame: &MediaFrame) -> Vec<WireSegment> {
        if self.transport_view == TransportView::Full {
            self.session.wire_media_spans(frame.byte_range.clone())
        } else {
            vec![]
        }
    }

    fn transport_parts(&self, f: &MediaFrame) -> Vec<TransportPart> {
        if self.transport_view != TransportView::Full {
            return vec![];
        }
        if self.session.supports_wire_mapping() {
            return self
                .frame_wire_spans(f)
                .into_iter()
                .filter_map(|part| {
                    let id = part.record;
                    let wire = self.session.transport_event(id)?.wire.as_ref()?;
                    let number = wire.chunk_number.unwrap_or(id.0 as usize);
                    Some(TransportPart {
                        field: TimingField::Wire(id),
                        number,
                        description: t!("interleave_wire", protocol = wire.kind.protocol, part = number, kind = wire.kind.label, transport = id.0, bytes = part.media.len(), record = f.id.0, offset = part.wire.start : {:X}).into_owned(),
                    })
                })
                .collect();
        }
        if !self.session.has_packet_arrivals {
            return vec![];
        }
        f.packet_ids
            .iter()
            .filter_map(|&id| {
                let packet = self.session.packet(id)?;
                Some(TransportPart {
                    field: TimingField::Packet(id),
                    number: id.0 as usize,
                    description: t!(
                        "interleave_packet",
                        protocol = packet.protocol,
                        packet = id.0,
                        bytes = packet.byte_range.len(),
                        count = packet.all_frame_ids().count()
                    )
                    .into_owned(),
                })
            })
            .collect()
    }

    /// Use the wire fragment under the cursor without reparenting the tree.
    /// A folded packet or an HTTP header still belongs to its original row.
    pub fn selected_timing_field(&self) -> Option<TimingField> {
        match self.selection.anchor {
            EntityAnchor::Transport(id) => {
                return Some(TimingField::Wire(self.mounted_byte_record().unwrap_or(id)));
            }
            EntityAnchor::Packet(id)
                if self.session.has_packet_arrivals
                    && self.session.format.layout() != analyzer_core::RecordLayout::Samples =>
            {
                return Some(TimingField::Packet(id));
            }
            _ => {}
        }
        let view = self.inspect_view.as_ref()?;
        let node = view.tree.get(self.selection.selected_node_id?)?;
        node.parent?;
        let profile = self.session.format.profile;
        match node.name() {
            field if profile.decode_fields.contains(&field) => Some(TimingField::Decode),
            field if profile.presentation_fields.contains(&field) => {
                Some(TimingField::Presentation)
            }
            _ => match self.selected_syntax_layer()? {
                SyntaxLayer::Codec => Some(TimingField::Codec),
                SyntaxLayer::Container => Some(TimingField::Container),
                SyntaxLayer::Transport => None,
            },
        }
    }

    pub fn interleave_window(
        &self,
        count: usize,
        first: Option<usize>,
    ) -> Option<InterleaveWindow> {
        let session = &self.session;
        let selected = self.inspected_frame();
        let rows = self.timing_rows(crate::TimingMode::Interleave);
        let range = rows.window(selected, count, first);
        if range.is_empty() {
            return None;
        }
        let mut layers = SyntaxLayers::NONE;
        let mut records = Vec::with_capacity(range.len());
        for index in range {
            let f = session.frame(rows.get(index)?)?;
            let point = TimingPoint::new(session, f.id)?;
            let transport = self.transport_parts(f);
            let tag = match session.format.layout() {
                analyzer_core::RecordLayout::Tags => {
                    session.track(f.track_id).map(|t| match t.kind {
                        TrackKind::Video => t!("action_video"),
                        TrackKind::Audio => t!("action_audio"),
                        TrackKind::Script => t!("present_script"),
                        TrackKind::Signaling => t!("interleave_control"),
                        TrackKind::Unknown => t!("overview_unknown_track"),
                    })
                }
                analyzer_core::RecordLayout::Samples => {
                    session.enclosing_packet(f).map(|(_, label)| label.into())
                }
                analyzer_core::RecordLayout::Frames => Some(t!("interleave_frame")),
                _ => None,
            };
            let badge = frame_badge(session, f);
            let coding = match f.kind {
                FrameKind::VideoDelta | FrameKind::VideoKey => {
                    Some(format!("{} {}", f.codec.short_name(), badge))
                }
                FrameKind::Config => {
                    Some(t!("interleave_config", codec = f.codec.short_name()).into_owned())
                }
                FrameKind::Audio => Some(f.codec.short_name().to_owned()),
                FrameKind::Unit | FrameKind::Script | FrameKind::Signaling => None,
            };
            for (layer, present) in [
                (SyntaxLayer::Transport, !transport.is_empty()),
                (SyntaxLayer::Container, tag.is_some()),
                (SyntaxLayer::Codec, coding.is_some()),
            ] {
                if present {
                    layers = layers.with(layer, true);
                }
            }
            records.push(InterleavedRecord {
                point,
                transport,
                tag,
                coding,
                kind: f.kind,
                badge,
                visible: self.frame_visible(f.id),
            });
        }
        Some(InterleaveWindow {
            selected: records.iter().position(|r| Some(r.point.id) == selected),
            records,
            layers,
            transport: if session.supports_wire_mapping() {
                session.wire_protocol().unwrap_or("Transport").into()
            } else {
                t!("interleave_packets")
            },
            container: session.format.short_label(),
        })
    }

    pub(crate) fn trace_decode_time(&mut self, frame: FrameId) -> Vec<AppEffect> {
        let Some(f) = self.session.frame(frame) else {
            return Vec::new();
        };
        let format = self.session.format;
        if format.profile.decode_fields.is_empty() {
            return Vec::new();
        }
        let payload = f.payload_range.clone();
        let effects = self.open_in_view(crate::AnalysisView::Timing, EntityAnchor::Frame(frame));
        self.live.pin();
        self.timeline_axis = crate::TimelineAxisMode::Decode;
        self.timing_mode = crate::TimingMode::Track;
        self.inspector_tab = InspectorTab::SyntaxHex;
        self.inspector_data_mode = InspectorDataMode::ForceHex;
        self.select_record_field(TimingField::Decode, format, payload);
        self.ensure_field_visible();
        effects
    }

    /// Select an actual parsed field, in place. Changing the field leaves the
    /// current view intact. The explicit Inspect action opens these same bytes.
    pub(crate) fn select_timing_field(
        &mut self,
        frame: FrameId,
        field: TimingField,
    ) -> Vec<AppEffect> {
        let Some(f) = self.session.frame(frame) else {
            return vec![];
        };
        let before = self.current_position();
        let effects = match field {
            TimingField::Media { start, end } => {
                if start >= end
                    || start < f.byte_range.start
                    || end > f.byte_range.end
                    || self.inspected_frame() != Some(frame)
                    || !self.can_map_record()
                {
                    return vec![];
                }
                self.select_media_range(start..end)
            }
            TimingField::Wire(record) => {
                let Some(part) = self
                    .frame_wire_spans(f)
                    .into_iter()
                    .find(|p| p.record == record)
                else {
                    return vec![];
                };
                let Some((_, wire)) = self.session.wire_record_span(record) else {
                    return vec![];
                };
                let effects = self.select_anchor(EntityAnchor::Transport(record), false);
                self.byte_domain = Some(ByteDomain::Received);
                self.inspect_payload_byte(part.wire.start - wire.start);
                effects
            }
            TimingField::Container
                if self.session.format.layout() == analyzer_core::RecordLayout::Samples =>
            {
                let Some((packet, _)) = self.session.enclosing_packet(f) else {
                    return vec![];
                };
                self.byte_domain = None;
                let effects = self.select_packet_frame(packet, frame, false);
                if let Some(view) = &self.inspect_view
                    && let Some(node) = view.tree.nodes.iter().find(|n| n.name() == "box_type")
                {
                    self.select_syntax_node(node.id);
                }
                effects
            }
            TimingField::Packet(packet) => {
                if self.transport_view != TransportView::Full
                    || !self.session.has_packet_arrivals
                    || !f.packet_ids.contains(&packet)
                {
                    return vec![];
                }
                self.byte_domain = None;
                self.select_packet_frame(packet, frame, false)
            }
            _ => {
                let payload = f.payload_range.clone();
                let format = self.session.format;
                if self.selection.anchor != EntityAnchor::Frame(frame) {
                    self.byte_domain = None;
                }
                let effects = self.select_anchor(EntityAnchor::Frame(frame), false);
                self.select_record_field(field, format, payload);
                effects
            }
        };
        self.live.pin();
        self.inspector_tab = InspectorTab::SyntaxHex;
        self.inspector_data_mode = InspectorDataMode::ForceHex;
        self.ensure_field_visible();
        if before != self.current_position() {
            self.navigation.history.push(before);
        }
        effects
    }

    fn select_record_field(
        &mut self,
        field: TimingField,
        format: InputFormat,
        payload: std::ops::Range<usize>,
    ) {
        use TimingField::*;
        if format.layout() == analyzer_core::RecordLayout::Samples
            && let Some(slot) = self
                .selection
                .lineage_stack
                .slots
                .iter()
                .position(|s| s.role == analyzer_core::LayerRole::Frame)
            && slot != self.selection.lineage_stack.active_slot
        {
            self.select_lineage_slot(slot);
        }
        let Some(view) = &self.inspect_view else {
            return;
        };
        let names: &[&str] = match field {
            Container => format.profile.container_fields,
            Decode => format.profile.decode_fields,
            Presentation => format.profile.presentation_fields,
            Codec => {
                if let Some((id, ..)) = self.damaged_length() {
                    self.select_syntax_node(id);
                    return;
                }
                if let analyzer_core::ByteBacking::StreamSlice { layer_range, .. } = &view.backing
                    && !payload.is_empty()
                    && layer_range.contains(&payload.start)
                {
                    self.select_byte_offset(payload.start - layer_range.start);
                }
                return;
            }
            _ => return,
        };
        if let Some(id) = names.iter().find_map(|&name| {
            view.tree
                .nodes
                .iter()
                .find(|n| n.name() == name)
                .map(|n| n.id)
        }) {
            self.select_syntax_node(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnalysisView, AppCommand, RecordPartKind, SyntaxScope, TimingMode, WorkspaceEngine,
        timing_window,
    };
    use analyzer_inputs::demo;

    fn fixture() -> (WorkspaceEngine, FrameId) {
        let source = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let frame = source
            .diagnostics
            .iter()
            .find(|d| d.code == "DTS_ROLLBACK")
            .and_then(|d| d.frame_id)
            .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("http".into(), None, source)]);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Timing,
            anchor: EntityAnchor::Frame(frame),
        });
        engine.reduce(AppCommand::SetTimingMode(TimingMode::Interleave));
        (engine, frame)
    }

    fn selected_name(tab: &SessionState) -> &'static str {
        tab.inspect_view
            .as_ref()
            .unwrap()
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap()
            .name()
    }

    #[test]
    fn both_flv_timestamp_parts_and_the_derived_value_select_decode_time() {
        let (mut engine, _) = fixture();
        for name in [
            "timestamp_low24",
            "timestamp_extended",
            "effective_timestamp_ms",
        ] {
            let node = engine
                .active_tab()
                .inspect_view
                .as_ref()
                .unwrap()
                .tree
                .nodes
                .iter()
                .find(|n| n.name() == name)
                .unwrap()
                .id;
            engine.reduce(AppCommand::SelectSyntaxNode(node));
            assert_eq!(
                engine.active_tab().selected_timing_field(),
                Some(TimingField::Decode),
                "{name}"
            );
        }
    }

    #[test]
    fn rollback_and_payload_at_the_same_frame_have_independent_destinations() {
        let (mut engine, frame) = fixture();
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Overview));
        engine.reduce(AppCommand::SetTimelineAxis(
            crate::TimelineAxisMode::Presentation,
        ));
        let before = engine.active_tab().current_position();
        let action = engine
            .active_tab()
            .evidence_actions(frame)
            .into_iter()
            .find(|a| a.command == AppCommand::TraceDecodeTime(frame))
            .unwrap();
        let s = &engine.active_tab().session;
        assert_eq!(s.truncated_length(frame), Some((64, 4)));
        assert_eq!(
            s.frames
                .iter()
                .filter(|f| s.truncated_length(f.id).is_some())
                .count(),
            1
        );
        engine.reduce(action.command);
        let tab = engine.active_tab();
        assert_eq!(tab.analysis_view, AnalysisView::Timing);
        assert_eq!(tab.timing_mode, TimingMode::Track);
        assert_eq!(tab.timeline_axis, crate::TimelineAxisMode::Decode);
        assert_eq!(selected_name(tab), "timestamp_low24");
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), before);
        engine.reduce(AppCommand::TraceFrame { frame, http: false });
        let tab = engine.active_tab();
        assert_eq!(selected_name(tab), "nalu_length");
        assert_eq!(
            tab.damaged_length().map(|(_, lengths)| lengths),
            tab.session
                .length_shortfall(frame)
                .map(|(_, lengths)| lengths)
        );
    }

    #[test]
    fn interleaving_keeps_the_two_packet_fragments_distinct_and_back_restores_the_field() {
        let (mut engine, frame) = fixture();
        let tab = engine.active_tab();
        let grid = tab.interleave_window(7, None).unwrap();
        assert_eq!(grid.records.len(), 7);
        assert!(
            grid.records
                .windows(2)
                .all(|pair| pair[0].point.id.0 + 1 == pair[1].point.id.0)
        );
        assert!(grid.records.iter().any(|r| r.kind == FrameKind::Audio));
        assert!(grid.records.iter().all(|r| r.point.arrival.is_none()));
        assert_eq!(grid.layers, SyntaxLayers::ALL);
        let column = &grid.records[grid.selected.unwrap()];
        assert_eq!(column.point.id, frame);
        assert_eq!(column.tag.as_deref(), Some("Video"));
        assert_eq!(column.transport.len(), 2);
        assert_ne!(column.transport[0].field, column.transport[1].field);
        assert_eq!(
            (column.transport[0].number, column.transport[1].number),
            (1, 2)
        );
        assert!(
            column.transport[1]
                .description
                .contains("Chunk #2 · Transport #3")
        );
        let previous = timing_window(tab, 7, None).unwrap().previous.unwrap();
        assert_ne!(previous.id.0 + 1, frame.0);
        for part in &column.transport {
            let TimingField::Wire(id) = part.field else {
                panic!()
            };
            engine.reduce(AppCommand::SelectTimingField {
                frame,
                field: part.field,
            });
            let tab = engine.active_tab();
            assert_eq!(tab.selection.anchor, EntityAnchor::Transport(id));
            assert_eq!(tab.selected_timing_field(), Some(part.field));
            assert_eq!(tab.inspected_frame(), Some(frame));
            assert_eq!(tab.analysis_view, AnalysisView::Timing);
            assert_eq!(tab.byte_domain, Some(ByteDomain::Received));
            assert_eq!(tab.syntax_layers(), SyntaxLayers::ALL);
            let before = tab.current_position();
            engine.reduce(AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor: before.anchor,
            });
            assert_eq!(engine.active_tab().inspected_frame(), Some(frame));
            engine.reduce(AppCommand::NavigateBack);
            assert_eq!(engine.active_tab().current_position(), before);
        }
        engine.reduce(AppCommand::SetStripTransport(true));
        let tab = engine.active_tab();
        let media = tab.interleave_window(5, None).unwrap();
        assert!(!media.layers.contains(SyntaxLayer::Transport));
        let before = tab.current_position();
        engine.reduce(AppCommand::SelectTimingField {
            frame,
            field: column.transport[0].field,
        });
        assert_eq!(engine.active_tab().current_position(), before);
    }

    #[test]
    fn the_fragment_under_the_cursor_can_change_without_reparenting_the_tag() {
        let (mut engine, frame) = fixture();
        engine.reduce(AppCommand::TraceFrame { frame, http: true });
        let tab = engine.active_tab();
        let anchor = tab.selection.anchor;
        let field = tab.selection.selected_node_id;
        let span = tab.record_map().unwrap().field_span.unwrap();
        let parts = tab.session.wire_media_spans(span);
        assert_eq!(parts.len(), 2);
        assert_eq!(anchor, EntityAnchor::Transport(parts[0].record));
        assert_eq!(tab.mounted_byte_record(), Some(parts[0].record));
        engine.reduce(AppCommand::SelectDisplayByte(parts[1].wire.start));
        for domain in [ByteDomain::Media, ByteDomain::Received] {
            engine.reduce(AppCommand::SetByteDomain(domain));
            let tab = engine.active_tab();
            assert_eq!(tab.selection.anchor, anchor);
            assert_eq!(tab.inspected_frame(), Some(frame));
            assert_eq!(tab.selection.selected_node_id, field);
            assert_eq!(tab.mounted_byte_record(), Some(parts[1].record));
            assert_eq!(
                tab.selected_timing_field(),
                Some(TimingField::Wire(parts[1].record))
            );
            assert_eq!(tab.record_map().unwrap().cursor, Some(parts[1].media.start));
        }
        engine.reduce(AppCommand::SetStripTransport(true));
        assert_eq!(engine.active_tab().mounted_byte_record(), None);
        assert_eq!(
            engine.active_tab().record_map().unwrap().cursor,
            Some(parts[1].media.start)
        );
    }

    #[test]
    fn every_cell_resolves_a_parsed_field_and_hidden_layers_do_not_hide_other_children() {
        let (mut engine, frame) = fixture();
        let dispatch = |engine: &mut WorkspaceEngine, field| {
            engine.reduce(AppCommand::SelectTimingField { frame, field });
            selected_name(engine.active_tab())
        };
        for (field, name) in [
            (TimingField::Container, "tag_type"),
            (TimingField::Presentation, "composition_time"),
            (TimingField::Decode, "timestamp_low24"),
            (TimingField::Codec, "nalu_length"),
        ] {
            assert_eq!(dispatch(&mut engine, field), name);
        }
        let tab = engine.active_tab();
        let grid = tab.interleave_window(3, None).unwrap();
        let second = grid.records[grid.selected.unwrap()].transport[1].field;
        assert_eq!(dispatch(&mut engine, second), "nalu_length");
        let id = engine.active_tab().selection.selected_node_id.unwrap();
        let layers = SyntaxLayers::ALL.with(SyntaxLayer::Container, false);
        engine.reduce(AppCommand::SetSyntaxScope(SyntaxScope {
            layers,
            path_only: false,
        }));
        let tab = engine.active_tab();
        let rows = tab.syntax_rows();
        assert!(rows.iter().any(|r| r.layer == SyntaxLayer::Transport));
        assert!(
            rows.iter()
                .any(|r| r.layer == SyntaxLayer::Codec && r.id == id && !r.enclosing)
        );
        assert!(!rows.iter().any(|r| r.layer == SyntaxLayer::Container));
        let before = tab.current_position();
        engine.reduce(AppCommand::SetSyntaxScope(SyntaxScope {
            layers,
            path_only: true,
        }));
        assert!(
            engine
                .active_tab()
                .syntax_rows()
                .iter()
                .any(|r| r.layer == SyntaxLayer::Container)
        );
        engine.reduce(AppCommand::SetSyntaxScope(SyntaxScope {
            layers,
            path_only: false,
        }));
        assert_eq!(engine.active_tab().current_position(), before);
        assert_eq!(
            dispatch(&mut engine, TimingField::Decode),
            "timestamp_low24"
        );
        assert!(
            engine
                .active_tab()
                .syntax_scope
                .layers
                .contains(SyntaxLayer::Container)
        );
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), before);
    }

    #[test]
    fn a_split_length_has_one_media_interval_and_two_verified_wire_parts() {
        let (mut engine, frame) = fixture();
        let origin = engine.active_tab().current_position();
        assert!(engine.active_tab().record_map_open);
        engine.reduce(AppCommand::ToggleRecordMap);
        assert!(!engine.active_tab().record_map_open);
        assert_eq!(engine.active_tab().current_position(), origin);
        let map = engine.active_tab().record_map().unwrap();
        assert_eq!(map.frame, frame);
        assert_eq!(map.layers, SyntaxLayers::ALL);
        let lane = |layer| &map.lanes.iter().find(|r| r.layer == layer).unwrap().parts;
        let http = lane(SyntaxLayer::Transport);
        let flv = lane(SyntaxLayer::Container);
        let avc = lane(SyntaxLayer::Codec);
        assert_eq!(http.len(), 2);
        assert_eq!(
            flv.iter().map(|s| s.kind).collect::<Vec<_>>(),
            [
                RecordPartKind::TagHeader,
                RecordPartKind::MediaHeader,
                RecordPartKind::Payload
            ]
        );
        assert_eq!(avc[0].kind, RecordPartKind::PayloadLength);
        assert_eq!(avc[0].range.len(), 4);
        assert_eq!(avc[1].range.len(), 4);
        assert_eq!(avc[1].kind, RecordPartKind::TruncatedPayload);
        assert_eq!(http[0].range.end, http[1].range.start);
        assert_eq!(http[0].range.end, avc[0].range.start + 2);
        assert!(http[0].received_at.unwrap() + http[0].range.len() < http[1].received_at.unwrap());
        for (parts, range) in [
            (http, map.range.clone()),
            (flv, map.range.clone()),
            (avc, flv[2].range.clone()),
        ] {
            assert_eq!(parts.first().unwrap().range.start, range.start);
            assert_eq!(parts.last().unwrap().range.end, range.end);
            assert!(parts.windows(2).all(|w| w[0].range.end == w[1].range.start));
        }
        for part in [&http[1], &avc[0], &flv[0], &avc[1]] {
            engine.reduce(AppCommand::SelectTimingField {
                frame,
                field: part.field,
            });
            let tab = engine.active_tab();
            assert_eq!(tab.analysis_view, AnalysisView::Timing);
            assert_eq!(tab.inspected_frame(), Some(frame));
            assert_eq!(tab.record_map().unwrap().cursor, Some(part.range.start));
            assert_eq!(tab.byte_domain, Some(ByteDomain::Received));
            assert!(tab.packet_branch.is_some());
            if part.range == avc[0].range {
                assert_eq!(selected_name(tab), "nalu_length");
                let mapped = tab.record_map().unwrap();
                let split = http[1].range.start;
                assert_eq!(mapped.field_span, Some(avc[0].range.clone()));
                assert_eq!(mapped.field_overlap(&http[0]), Some(split - 2..split));
                assert_eq!(mapped.field_overlap(&http[1]), Some(split..split + 2));
                assert_eq!(mapped.field_overlap(&avc[1]), None);
                let p = tab.navigation_bytes();
                let view = tab.inspect_view.as_ref().unwrap();
                let span = view
                    .tree
                    .get(tab.selection.selected_node_id.unwrap())
                    .unwrap()
                    .span
                    .byte_range();
                assert_eq!(
                    p.display_ranges(span)
                        .iter()
                        .map(|r| r.len())
                        .collect::<Vec<_>>(),
                    [2, 2]
                );
            }
        }
        engine.reduce(AppCommand::SetStripTransport(true));
        let tab = engine.active_tab();
        let hidden = tab.record_map().unwrap();
        assert!(!hidden.layers.contains(SyntaxLayer::Transport));
        assert_eq!(hidden.range, map.range);
        assert_eq!(hidden.cursor, Some(avc[1].range.start));
    }

    #[test]
    fn explicit_field_destinations_restore_only_the_target_layer_and_its_byte() {
        let (mut engine, frame) = fixture();
        engine.reduce(AppCommand::SelectTimingField {
            frame,
            field: TimingField::Codec,
        });
        let view = engine.active_tab().inspect_view.clone().unwrap();
        let id = engine.active_tab().selection.selected_node_id.unwrap();
        let pos = view.tree.get(id).unwrap().span.byte_range().start + 1;
        engine.reduce(AppCommand::SelectByteOffset(pos));
        let container = SyntaxLayers::NONE.with(SyntaxLayer::Container, true);
        let hide = AppCommand::SetSyntaxScope(SyntaxScope {
            layers: container,
            path_only: false,
        });
        engine.reduce(hide.clone());
        assert!(!engine.active_tab().visible_syntax_nodes().contains(&id));
        engine.reduce(AppCommand::RevealSyntaxField);
        let tab = engine.active_tab();
        assert!(tab.visible_syntax_nodes().contains(&id));
        assert_eq!(tab.selection.selected_byte_offset, Some(pos));
        assert_eq!(
            tab.syntax_scope.layers,
            container.with(SyntaxLayer::Codec, true)
        );
        engine.reduce(hide);
        let offset = engine
            .active_tab()
            .navigation_bytes()
            .to_display(pos)
            .unwrap();
        engine.reduce(AppCommand::SelectDisplayByte(offset));
        assert!(engine.active_tab().visible_syntax_nodes().contains(&id));
        let before = engine.active_tab().current_position();
        engine.reduce(AppCommand::SelectTimingField {
            frame,
            field: TimingField::Media {
                start: 0,
                end: usize::MAX,
            },
        });
        assert_eq!(engine.active_tab().current_position(), before);
    }
}
