use analyzer_core::{AnalysisKey, EntityAnchor, FrameId, FrameKind, PacketId};

use super::WorkspaceEngine;
use crate::{AnalysisView, AppEffect, SessionId, SessionState, StageDataKind, SyncMode};

/// B minus A in microseconds for clocks, or records for frame index.
/// For fragmented frames, arrival deltas refer to the matching packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComparisonMatch {
    pub anchor: EntityAnchor,
    pub analysis: Option<AnalysisKey>,
    pub delta: i128,
}

impl ComparisonMatch {
    pub fn is_selected(self, tab: &SessionState) -> bool {
        self.anchor == tab.selection.anchor && self.analysis == tab.selection.analysis
    }
}

/// The same HTTP chunk can supply more than one inspected packet.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Endpoint {
    id: SessionId,
    anchor: EntityAnchor,
    analysis: Option<AnalysisKey>,
    packet: Option<PacketId>,
    frame: Option<FrameId>,
}

impl From<&SessionState> for Endpoint {
    fn from(tab: &SessionState) -> Self {
        let (packet, frame) = tab.inspected_media();
        Self {
            id: tab.id,
            anchor: tab.selection.anchor,
            analysis: tab.selection.analysis,
            packet,
            frame,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct SwappedPair {
    a: Endpoint,
    b: Endpoint,
    mode: SyncMode,
    delta: i128,
}

impl SessionState {
    /// Show the existing selection without seeking to another track.
    pub fn comparison_view(&self) -> AnalysisView {
        match self.stage_data {
            StageDataKind::Video { .. } => AnalysisView::Video,
            StageDataKind::Audio { .. } => AnalysisView::Audio,
            _ => AnalysisView::Timing,
        }
    }
}

impl WorkspaceEngine {
    pub(super) fn linked_secondary(&self) -> Option<SessionId> {
        self.secondary_tab
            .filter(|_| self.sync_link.locked && self.sync_link.mode != SyncMode::Off)
    }

    /// Nearest-neighbor alignment is asymmetric. Swapping two displayed
    /// pictures must be reversible even with different sample intervals.
    pub(super) fn swapped_pair(&self, id: SessionId) -> Option<SwappedPair> {
        let secondary = self.secondary_tab().filter(|tab| tab.id == id)?;
        let matched = self.comparison_match()?;
        matched.is_selected(secondary).then(|| SwappedPair {
            a: secondary.into(),
            b: self.active_tab().into(),
            mode: self.sync_link.mode,
            delta: -matched.delta,
        })
    }

    fn current_swap(&self) -> Option<SwappedPair> {
        let pair = self.swapped?;
        (self.sync_link.locked
            && pair.mode == self.sync_link.mode
            && pair.a == self.active_tab().into()
            && pair.b == self.secondary_tab()?.into())
        .then_some(pair)
    }

    /// A synthetic record counter or a per-track RTP origin cannot align
    /// independent recordings. Leave those modes out of the picker.
    pub fn can_sync(&self, other: SessionId, mode: SyncMode) -> bool {
        let Some(secondary) = self.tab_by_id(other) else {
            return false;
        };
        let primary = self.active_tab();
        match mode {
            SyncMode::Pts => primary.timeline_model.presentation.tracks().any(|t| {
                !t.local_clock
                    && secondary
                        .timeline_model
                        .presentation
                        .tracks()
                        .any(|u| !u.local_clock && u.kind == t.kind)
            }),
            SyncMode::Dts => [primary, secondary]
                .into_iter()
                .all(|tab| tab.session.has_decode_clock()),
            SyncMode::ArrivalUs => {
                primary.session.has_packet_arrivals && secondary.session.has_packet_arrivals
            }
            SyncMode::FrameIndex => {
                !primary.session.frames.is_empty() && !secondary.session.frames.is_empty()
            }
            SyncMode::Off => true,
        }
    }

    /// Use the same match for navigation and presentation. Absence means the
    /// previous selection in B is not a valid result for this position in A.
    pub fn comparison_match(&self) -> Option<ComparisonMatch> {
        if !self.sync_link.locked {
            return None;
        }
        let primary = self.active_tab();
        let secondary = self.secondary_tab()?;
        if !self.can_sync(secondary.id, self.sync_link.mode) {
            return None;
        }
        if let Some(pair) = self.current_swap() {
            return Some(ComparisonMatch {
                anchor: pair.b.anchor,
                analysis: pair.b.analysis,
                delta: pair.delta,
            });
        }
        let other = &secondary.session;
        let frame = primary.session.frame(primary.inspected_frame()?)?;
        // Clock alignment applies only to media. Config and metadata records
        // frequently share a zero timestamp across completely different tracks.
        if self.sync_link.mode != SyncMode::FrameIndex
            && !matches!(
                frame.kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
            )
        {
            return None;
        }
        let mut analysis = None;
        let (anchor, delta) = match self.sync_link.mode {
            SyncMode::Off => return None,
            SyncMode::FrameIndex => {
                let target = other
                    .frames
                    .get(frame.index)
                    .or_else(|| other.frames.last())?;
                (
                    EntityAnchor::Frame(target.id),
                    target.index as i128 - frame.index as i128,
                )
            }
            SyncMode::Pts => {
                let origin = primary.timeline_model.presentation.track(frame.track_id)?;
                if origin.local_clock {
                    return None;
                }
                let (_, at) = primary.presentation_position()?;
                let target = secondary
                    .timeline_model
                    .presentation
                    .tracks()
                    .filter(|track| track.kind == origin.kind && !track.local_clock)
                    .filter_map(|track| track.nearest(at))
                    .min_by_key(|p| (p.at.abs_diff(at), p.id))?;
                let (id, key) = target.video_step(other)?.destination(other)?;
                analysis = key;
                let anchor = match key {
                    Some(key) => other.resolve_analysis(key)?,
                    None => EntityAnchor::Frame(id),
                };
                (anchor, i128::from(target.at) - i128::from(at))
            }
            SyncMode::Dts => {
                let at = primary.session.decode_time_us(frame.id)?;
                let target = other.nearest_decode_us(at, Some(frame.kind))?;
                (
                    EntityAnchor::Frame(target),
                    i128::from(other.decode_time_us(target)?) - i128::from(at),
                )
            }
            SyncMode::ArrivalUs => {
                let packet = primary
                    .inspected_packet()
                    .or_else(|| frame.packet_ids.first().copied())?;
                let arrival = primary.session.packet(packet)?.arrival_us;
                let (id, matched) = other.nearest_arrival_match(arrival, Some(frame.kind))?;
                let target = other.packet(id)?;
                // An aggregate packet alone does not identify the matched track.
                let anchor = if target.extra_frame_ids.is_empty() {
                    EntityAnchor::Packet(id)
                } else {
                    EntityAnchor::Frame(matched)
                };
                (anchor, i128::from(target.arrival_us) - i128::from(arrival))
            }
        };
        Some(ComparisonMatch {
            anchor,
            analysis,
            delta,
        })
    }

    /// Syntax navigation can change the packet or frame within one HTTP
    /// record. Check the final selection once, independently of scroll requests.
    pub(super) fn update_comparison(
        &mut self,
        primary: Endpoint,
        secondary: SessionId,
        effects: &mut Vec<AppEffect>,
    ) {
        let linked = self.linked_secondary();
        if linked == Some(secondary) {
            // Switching sources already aligns the newly active tab.
            if self.active_tab == primary.id && primary != self.active_tab().into() {
                self.sync_secondary_if_linked(effects);
            }
            return;
        }

        // Resume a held primary on unlock. An idle capture may never publish
        // another snapshot, so release the old live reference immediately too.
        if linked.is_none() && self.active_tab == primary.id {
            let tab = self.active_tab_mut();
            effects.extend(tab.release_comparison(false));
            if primary.anchor != tab.selection.anchor {
                self.scroll_to_selection(effects);
            }
        }
        if let Some(tab) = self.tab_by_id_mut(secondary)
            && tab.live.is_live
            && tab.live.following
        {
            effects.extend(tab.set_live_follow(true));
            if secondary == self.active_tab {
                self.reveal_selection(effects);
            }
        }
    }

    pub(super) fn sync_secondary_if_linked(&mut self, effects: &mut Vec<AppEffect>) {
        self.swapped = self.current_swap();
        if let Some(target) = self.comparison_match()
            && let Some(sid) = self.secondary_tab
            && let Some(tab) = self.tab_by_id_mut(sid)
            && !target.is_selected(tab)
        {
            effects.extend(match target.analysis {
                Some(key) => tab.select_analysis(key, false),
                None => tab.select_anchor(target.anchor, false),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use analyzer_inputs::{ByteSource, SessionBuilder, SessionOrigin, demo, ingest};

    use super::*;
    use crate::{AppCommand, SyncLink};

    #[test]
    fn a_locked_comparison_follows_the_inspected_packet_within_one_chunk() {
        let http = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let other =
            analyzer_inputs::Inputs::from_bytes("b.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let (mut engine, _) =
            WorkspaceEngine::new(vec![("http".into(), None, http), ("b".into(), None, other)]);
        let tab = engine.active_tab();
        let chunk = tab.frame_wire_spans(tab.session.frame(FrameId(3)).unwrap())[0].record;
        engine.reduce(AppCommand::RevealTransportPackets(chunk));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::FrameIndex,
            locked: true,
        }));
        let tab = engine.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let packet = |frame| {
            let (id, _) = view
                .transport_packet_nodes()
                .find(|&(_, p)| tab.session.packet(p).unwrap().frame_id == Some(frame))
                .unwrap();
            (id, view.tree.get(id).unwrap().span)
        };
        let (first, a) = packet(FrameId(3));
        let (second, b) = packet(FrameId(5));
        let aligned = |engine: &WorkspaceEngine, frame| {
            assert_eq!(
                engine.active_tab().selection.anchor,
                EntityAnchor::Transport(chunk)
            );
            assert_eq!(engine.active_tab().inspected_frame(), Some(frame));
            assert_eq!(
                engine.comparison_match().unwrap().anchor,
                EntityAnchor::Frame(frame)
            );
            assert_eq!(
                engine.secondary_tab().unwrap().inspected_frame(),
                Some(frame)
            );
        };
        for (cmd, expected) in [
            (AppCommand::SelectSyntaxNode(first), FrameId(3)),
            (AppCommand::SelectSyntaxNode(second), FrameId(5)),
            (AppCommand::SelectBit(a.start), FrameId(3)),
            (
                AppCommand::SelectByteOffset(b.byte_range().start),
                FrameId(5),
            ),
            (
                AppCommand::ExecuteSemanticAction(crate::ViewTarget::InspectByteRange(
                    a.byte_range(),
                )),
                FrameId(3),
            ),
            (AppCommand::StepSyntaxNode { forward: true }, FrameId(4)),
        ] {
            engine.reduce(cmd);
            aligned(&engine, expected);
        }
        engine.reduce(AppCommand::MoveWithinTree { expand: false });
        assert_eq!(engine.comparison_match(), None);
        engine.reduce(AppCommand::MoveWithinTree { expand: true });
        aligned(&engine, engine.active_tab().inspected_frame().unwrap());
        engine.reduce(AppCommand::ClearSelection);
        assert_eq!(engine.comparison_match(), None);
        engine.reduce(AppCommand::SelectSyntaxNode(second));
        aligned(&engine, FrameId(5));
        let original = engine.active_tab().current_position();
        engine.reduce(AppCommand::SwapComparison(engine.secondary_tab.unwrap()));
        assert_eq!(engine.secondary_tab().unwrap().current_position(), original);
    }

    #[test]
    fn swapping_sources_keeps_the_pair_and_stage_until_the_next_seek() {
        let a = analyzer_inputs::Inputs::from_bytes("a.flv", demo::build_demo_flv_bytes(), None)
            .unwrap();
        let first = a
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        let source = ByteSource::from_bytes("b.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        for frame in draft
            .frames
            .iter_mut()
            .filter(|f| f.kind == FrameKind::Audio)
        {
            frame.pts_ms += 46;
            frame.dts_ms += 46;
        }
        let b = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::LiveTransport)
            .snapshot(source, &mut draft)
            .unwrap();
        let (mut engine, _) =
            WorkspaceEngine::new(vec![("a".into(), None, a), ("b".into(), None, b)]);
        let a = engine.active_tab;
        let b = engine.tabs[1].id;
        let first = EntityAnchor::Frame(first);
        engine.reduce(AppCommand::SelectAnchor(first));
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Audio));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::Pts,
            locked: true,
        }));
        for (tab, delta) in [(b, -46000), (a, 46000), (b, -46000)] {
            engine.reduce(AppCommand::SwapComparison(tab));
            assert_eq!(engine.active_tab, tab);
            assert_eq!(engine.active_tab().analysis_view, AnalysisView::Audio);
            assert_eq!(engine.active_tab().selection.anchor, first);
            assert_eq!(engine.secondary_tab().unwrap().selection.anchor, first);
            assert_eq!(engine.comparison_match().unwrap().delta, delta);
        }
        // Re-seeking after the swap uses the normal nearest point in A at 38 ms.
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::ContainerHeader));
        engine.reduce(AppCommand::SelectAnchor(first));
        assert_eq!(engine.comparison_match().unwrap().delta, -8000);
        assert_ne!(engine.secondary_tab().unwrap().selection.anchor, first);
        engine.reduce(AppCommand::SetSecondaryTab(None));
        engine.reduce(AppCommand::SwapComparison(a));
        assert_eq!(engine.active_tab, b);
    }
}
