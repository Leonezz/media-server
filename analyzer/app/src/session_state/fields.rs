//! An explicit, read-only field comparison. A peer has its own syntax tree
//! and replay context, independent of the preview and the selected record.
use std::sync::Arc;

use analyzer_core::{
    AnalysisSession, EntityAnchor, FrameId, InspectTarget, InspectView, LayerRole, SubUnitId,
    inspect_lineage_node,
};
use analyzer_playback::Playback;
use wire_codec::{InspectFocus, SyntaxValue};

use super::{SelectionState, SessionState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldPeer {
    Previous,
    Next,
    Candidate,
}

#[derive(Debug)]
pub struct FieldReading {
    pub anchor: EntityAnchor,
    pub peer: FieldPeer,
    pub value: Option<String>,
    pub bits: Option<u32>,
    pub chunk: Option<usize>,
    pub problem: Option<String>,
}

impl FieldReading {
    fn read(&mut self, view: &InspectView, path: &str) -> bool {
        let Some(node) = view.tree.find_by_path(path) else {
            return false;
        };
        if view.tree.node_path(node.id) != path
            || matches!(
                node.value,
                SyntaxValue::Group | SyntaxValue::OmittedRange { .. }
            )
        {
            return false;
        }
        self.value = Some(node.formatted_value());
        self.bits = Some(node.span.effective_bits);
        true
    }
}

struct FieldContext {
    readers: Playback,
    unit: SubUnitId,
    branch: String,
    focus: Option<InspectFocus>,
}

impl FieldContext {
    // Container records can insert configuration, delimiters or metadata.
    // Match the occurrence among like units, preserving repeated siblings.
    fn peer_unit(&self, session: &AnalysisSession, peer: FrameId) -> Option<SubUnitId> {
        let origin = session.sub_unit(self.unit)?;
        let occurrences = |frame: FrameId| {
            session
                .frame(frame)
                .into_iter()
                .flat_map(|f| f.sub_units.iter().copied())
                .filter(|&id| session.sub_unit(id).is_some_and(|u| u.kind == origin.kind))
        };
        // A record may start with several hidden updates before the displayed
        // picture. Compare like presentations when the raw ordinal is ambiguous.
        // A single unit on either side can still expose a changed show flag.
        let ambiguous =
            occurrences(origin.frame_id).nth(1).is_some() || occurrences(peer).nth(1).is_some();
        let role = |id| {
            let graph = session.presentation();
            let action = graph.action_for_unit(id)?;
            let analyzer_core::presentation::ActionKind::Reconstruct(picture) = action.kind else {
                return None;
            };
            let spatial = graph
                .picture(picture)?
                .layer
                .map(|layer| (layer.extended, layer.spatial));
            Some((action.display.is_some(), spatial))
        };
        let selected = role(self.unit);
        let matches = |&id: &SubUnitId| !ambiguous || role(id) == selected;
        let ordinal = occurrences(origin.frame_id)
            .filter(matches)
            .position(|id| id == self.unit)?;
        occurrences(peer).filter(matches).nth(ordinal)
    }
}

pub struct FieldComparison {
    pub path: String,
    pub current: String,
    pub readings: Vec<FieldReading>,
}

/// Captured at the point of an explicit compare action. Keep all parsing
/// and reference traversal on the worker, even for a single sibling.
pub struct FieldQuery {
    session: Arc<AnalysisSession>,
    anchor: EntityAnchor,
    target: InspectTarget,
    role: LayerRole,
    path: String,
    current: String,
    context: Option<FieldContext>,
}

impl SessionState {
    fn comparable_anchor(&self) -> Option<EntityAnchor> {
        if self.attachment_depth() != 0 {
            return None;
        }
        let view = self.inspect_view.as_ref()?;
        let node = view.tree.get(self.selection.selected_node_id?)?;
        if matches!(
            node.value,
            SyntaxValue::Group | SyntaxValue::OmittedRange { .. }
        ) {
            return None;
        }
        if let Some((packet, _)) = self.mounted_tag(node.id) {
            return self
                .session
                .packet(packet)?
                .frame_id
                .map(EntityAnchor::Frame);
        }
        if let EntityAnchor::Transport(id) = self.selection.anchor
            && self
                .session
                .transport_event(id)?
                .wire
                .as_ref()?
                .chunk_number
                .is_some()
        {
            return Some(self.selection.anchor);
        }
        self.inspected_frame().map(EntityAnchor::Frame)
    }

    /// Keep the toolbar predicate and command in agreement without
    /// allocating a path or formatting a value on every repaint.
    pub fn can_compare_field(&self) -> bool {
        self.comparable_anchor().is_some()
    }

    pub fn field_query(&self) -> Option<FieldQuery> {
        let anchor = self.comparable_anchor()?;
        let view = self.inspect_view.as_ref()?;
        let node = view.tree.get(self.selection.selected_node_id?)?;
        let (role, target, path) = if let Some((_, field)) = self.mounted_packet_field() {
            (LayerRole::Container, field.target, field.path)
        } else {
            // A diagnostic can open a packet even when ordinary frame
            // navigation prefers the codec layer.
            (
                self.selection.inspect_root(&self.session)?.role,
                view.target,
                view.tree.node_path(node.id),
            )
        };
        let context = self
            .containing_unit(view, node.id)
            .filter(|region| view.unit_loaded(region.unit))
            .and_then(|region| {
                // A mounted HTTP tag is compared in packet coordinates.
                // Its prefix differs, but the path below the unit is the same.
                let full = view.tree.node_path(node.id);
                let within = full.strip_prefix(&view.tree.node_path(region.branch))?;
                Some(FieldContext {
                    readers: self.playback,
                    unit: region.unit,
                    branch: path.strip_suffix(within)?.to_owned(),
                    focus: view.tree.arithmetic_group(node.id),
                })
            });
        Some(FieldQuery {
            session: self.session.clone(),
            anchor,
            target,
            role,
            path,
            current: node.formatted_value(),
            context,
        })
    }
}

impl FieldQuery {
    fn adjacent(&self, frame: FrameId) -> Vec<(FieldPeer, EntityAnchor)> {
        let mut peers = Vec::with_capacity(4);
        let Some(f) = self.session.frame(frame) else {
            return peers;
        };
        let ids = self.session.track_frames(f.track_id);
        let index = ids.partition_point(|&id| id < frame);
        for (kind, at) in [
            (FieldPeer::Previous, index.checked_sub(1)),
            (FieldPeer::Next, index.checked_add(1)),
        ] {
            if let Some(id) = at.and_then(|i| ids.get(i)) {
                peers.push((kind, EntityAnchor::Frame(*id)));
            }
        }
        // One candidate per list. A syntax candidate does not establish use
        // by the selected block. Actual usage is displayed by the video view.
        if let Some(picture) = self.session.picture_references(frame) {
            for list in 0..2 {
                if let Some(&id) = picture
                    .slices
                    .iter()
                    .flat_map(|s| s.lists[list].iter().flatten())
                    .find(|&&id| {
                        id != frame && peers.iter().all(|(_, a)| *a != EntityAnchor::Frame(id))
                    })
                {
                    peers.push((FieldPeer::Candidate, EntityAnchor::Frame(id)));
                }
            }
        }
        peers
    }

    fn read_peer(&self, reading: &mut FieldReading, cancelled: &mut dyn FnMut() -> bool) {
        let unit = if let (Some(ctx), EntityAnchor::Frame(frame)) = (&self.context, reading.anchor)
        {
            let Some(id) = ctx.peer_unit(&self.session, frame) else {
                return;
            };
            Some(id)
        } else {
            None
        };
        let anchor = match (self.role, unit) {
            (LayerRole::CodecUnit, Some(id)) => EntityAnchor::SubUnit(id),
            _ => reading.anchor,
        };
        let selection = SelectionState::resolve(&self.session, anchor, self.role);
        let Some(root) = selection
            .inspect_root(&self.session)
            .filter(|root| root.target == self.target)
        else {
            return;
        };
        let Ok(view) = inspect_lineage_node(&self.session, root) else {
            reading.problem = Some(rust_i18n::t!("bitstream_field_missing").into_owned());
            return;
        };
        let Some(context) = &self.context else {
            reading.read(&view, &self.path);
            return;
        };
        let region = match unit {
            Some(id) => view.region_for_unit(&self.session, id),
            None => view
                .tree
                .find_by_path(&context.branch)
                .filter(|n| view.tree.node_path(n.id) == context.branch)
                .and_then(|n| view.unit_region(&self.session, n.id)),
        };
        let Some(region) = region else {
            return;
        };
        let Some(suffix) = self.path.strip_prefix(&context.branch) else {
            return;
        };
        let path = view.tree.node_path(region.branch) + suffix;
        if reading.read(&view, &path) {
            return;
        }
        let Some(inspect) = context.readers.unit_inspector(&self.session, region.unit) else {
            return;
        };
        match analyzer_playback::read_unit_page(
            &self.session,
            &view,
            region,
            inspect,
            context.focus,
            cancelled,
        ) {
            Ok(page) => {
                if let Some(page) = page
                    && !reading.read(&page, &path)
                {
                    reading.problem = page.unit_error(region.unit).map(str::to_owned);
                }
            }
            Err(failure) => reading.problem = Some(super::unit::failure_message(failure)),
        }
    }

    /// Stop a superseded comparison during reference replay, and never
    /// publish a subset of its peers as if it were a complete comparison.
    pub fn run(self, mut cancelled: impl FnMut() -> bool) -> Option<FieldComparison> {
        let mut interrupted = false;
        let mut stop = || {
            interrupted |= cancelled();
            interrupted
        };
        let peers = match self.anchor {
            EntityAnchor::Frame(frame) => self.adjacent(frame),
            EntityAnchor::Transport(id) => {
                let mut result = vec![];
                for (kind, at) in [
                    (FieldPeer::Previous, id.0.checked_sub(1)),
                    (FieldPeer::Next, id.0.checked_add(1)),
                ] {
                    if let Some(record) = at.and_then(|i| self.session.transport.get(i as usize))
                        && record.wire.as_ref().is_some_and(|h| {
                            h.chunk_number.is_some() && h.kind.target == self.target
                        })
                    {
                        result.push((kind, EntityAnchor::Transport(record.id)));
                    }
                }
                result
            }
            _ => vec![],
        };
        let mut readings = Vec::with_capacity(peers.len());
        for (peer, anchor) in peers {
            if stop() {
                return None;
            }
            let chunk = match anchor {
                EntityAnchor::Transport(id) => self
                    .session
                    .transport_event(id)
                    .and_then(|e| e.wire.as_ref()?.chunk_number),
                _ => None,
            };
            let mut reading = FieldReading {
                anchor,
                peer,
                chunk,
                value: None,
                bits: None,
                problem: None,
            };
            self.read_peer(&mut reading, &mut stop);
            readings.push(reading);
        }
        (!stop()).then_some(FieldComparison {
            path: self.path,
            current: self.current,
            readings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppCommand, WorkspaceEngine};
    use analyzer_inputs::demo;

    #[test]
    fn peer_comparisons_do_not_substitute_hidden_updates_for_displayed_pictures() {
        for bytes in [
            include_bytes!("../../../decode/tests/av1-ref.ivf").as_slice(),
            include_bytes!("../../../decode/tests/vp9-refs.ivf").as_slice(),
        ] {
            let s = analyzer_inputs::Inputs::from_bytes("refs.ivf", bytes.into(), None).unwrap();
            let graph = s.presentation();
            let shown = |frame| {
                graph
                    .actions_for_record(frame)
                    .find(|action| action.display.is_some())
                    .unwrap()
                    .units[0]
            };
            let first = shown(FrameId(0));
            let second = shown(FrameId(1));
            let hidden = graph
                .actions_for_record(FrameId(1))
                .find(|action| {
                    action.display.is_none()
                        && matches!(
                            action.kind,
                            analyzer_core::presentation::ActionKind::Reconstruct(_)
                        )
                })
                .unwrap()
                .units[0];
            assert_ne!(second, hidden);
            let selected = |unit| FieldContext {
                readers: Playback::default(),
                unit,
                branch: String::new(),
                focus: None,
            };
            assert_eq!(selected(first).peer_unit(&s, FrameId(1)), Some(second));
            assert_eq!(selected(second).peer_unit(&s, FrameId(0)), Some(first));
            assert_eq!(selected(hidden).peer_unit(&s, FrameId(0)), None);
        }
    }

    #[test]
    fn comparing_a_sequence_gap_uses_the_inspected_rtp_layer() {
        // Three raw IPv4/UDP/RTP packets, each with one H.264 picture.
        let mut pcap = vec![
            0xd4, 0xc3, 0xb2, 0xa1, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 101, 0, 0,
            0,
        ];
        for seq in [11u16, 13, 14] {
            pcap.extend_from_slice(&[0; 8]);
            pcap.extend_from_slice(&[44, 0, 0, 0, 44, 0, 0, 0]);
            pcap.extend_from_slice(&[
                0x45, 0, 0, 44, 0, 0, 0, 0, 64, 17, 0, 0, 127, 0, 0, 1, 127, 0, 0, 1, 0, 0, 0, 0,
                0, 24, 0, 0, 0x80, 0xe0,
            ]);
            pcap.extend_from_slice(&seq.to_be_bytes());
            pcap.extend_from_slice(&(3000 * u32::from(seq)).to_be_bytes());
            pcap.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a, 0x22, 0x33]);
        }
        let source = analyzer_inputs::Inputs::from_bytes("rtp.pcap", pcap.into(), None).unwrap();
        let issue = source
            .diagnostics
            .iter()
            .find(|d| d.code == "RTP_SEQ_GAP")
            .unwrap()
            .id;
        let (mut engine, _) = WorkspaceEngine::new(vec![("rtp".into(), None, source)]);
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Issue(issue)));
        let field = engine
            .active_tab()
            .inspect_view
            .as_ref()
            .unwrap()
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "sequence_number")
            .unwrap()
            .id;
        engine.reduce(AppCommand::SelectSyntaxNode(field));
        let tab = engine.active_tab();
        assert_eq!(tab.selection.preferred_role, LayerRole::CodecUnit);
        assert!(tab.can_compare_field());
        let comparison = tab.field_query().unwrap().run(|| false).unwrap();
        assert_eq!(comparison.current, "13");
        assert_eq!(comparison.readings[0].value.as_deref(), Some("11"));
        assert_eq!(comparison.readings[1].value.as_deref(), Some("14"));
    }

    #[test]
    fn comparing_a_dts_is_read_only_and_does_not_use_the_interleaved_audio() {
        let source = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let id = source
            .diagnostics
            .iter()
            .find(|d| d.code == "DTS_ROLLBACK")
            .unwrap()
            .frame_id
            .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("http".into(), None, source)]);
        engine.reduce(AppCommand::TraceDecodeTime(id));
        let tab = engine.active_tab();
        let snapshot = tab.current_position();
        let report = tab.field_query().unwrap().run(|| false).unwrap();
        assert!(report.path.ends_with("timestamp_low24"));
        // The small unit fixture rolls back from 99 to 90. The native
        // demo uses a different, independently encoded GOP.
        assert_eq!(report.current, "90");
        let prev = &report.readings[0];
        assert_eq!(prev.peer, FieldPeer::Previous);
        assert_eq!(prev.value.as_deref(), Some("99"));
        assert_eq!(prev.bits, Some(24));
        assert_eq!(tab.current_position(), snapshot);
    }

    #[test]
    fn folding_a_split_packet_keeps_its_selected_field_and_wire_byte() {
        let source = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let id = source
            .diagnostics
            .iter()
            .find(|d| d.code == "CORRUPTED_FRAME")
            .unwrap()
            .frame_id
            .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("http".into(), None, source)]);
        engine.reduce(AppCommand::TraceFrame {
            frame: id,
            http: true,
        });
        let before = engine.active_tab().current_position();
        let field = engine.active_tab().selection.selected_node_id.unwrap();
        let report = engine
            .active_tab()
            .field_query()
            .unwrap()
            .run(|| false)
            .unwrap();
        assert!(report.path.ends_with("nalu_length"));
        assert_eq!(report.current, "64");
        assert!(report.readings.iter().any(|row| row.value.is_some()));
        engine.reduce(AppCommand::FoldSyntaxRoots);
        assert!(
            engine
                .active_tab()
                .syntax_rows()
                .iter()
                .all(|row| row.depth == 0)
        );
        assert_eq!(engine.active_tab().current_position(), before);
        engine.reduce(AppCommand::RevealSyntaxField);
        assert!(
            engine
                .active_tab()
                .syntax_rows()
                .iter()
                .any(|row| !row.enclosing && row.id == field)
        );
        assert_eq!(engine.active_tab().current_position(), before);
        let tab = engine.active_tab_mut();
        let packet = tab.inspected_packet().unwrap();
        Arc::make_mut(&mut tab.session).packets[packet.0 as usize].frame_id = None;
        assert!(!tab.can_compare_field());
        assert!(tab.field_query().is_none());
    }
}
