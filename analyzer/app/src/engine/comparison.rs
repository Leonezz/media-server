use analyzer_core::{EntityAnchor, FrameKind, PacketId};

use super::WorkspaceEngine;
use crate::{AnalysisView, AppEffect, SessionId, SessionState, StageDataKind, SyncMode};

/// B minus A in microseconds for clocks, or records for frame index.
/// For fragmented frames, arrival deltas refer to the matching packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComparisonMatch {
    pub anchor: EntityAnchor,
    pub delta: i128,
}

/// The same HTTP chunk can supply more than one inspected packet.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Endpoint {
    id: SessionId,
    anchor: EntityAnchor,
    packet: Option<PacketId>,
}

impl From<&SessionState> for Endpoint {
    fn from(tab: &SessionState) -> Self {
        Self {
            id: tab.id,
            anchor: tab.selection.anchor,
            packet: tab.inspected_packet(),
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
    /// Nearest-neighbor alignment is asymmetric. Swapping two displayed
    /// pictures must be reversible even with different sample intervals.
    pub(super) fn swapped_pair(&self, id: SessionId) -> Option<SwappedPair> {
        let secondary = self.secondary_tab().filter(|tab| tab.id == id)?;
        let matched = self.comparison_match()?;
        (matched.anchor == secondary.selection.anchor).then(|| SwappedPair {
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
                .all(|tab| tab.session.format == analyzer_core::InputFormat::Flv),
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
                let at = primary.session.frame_time(frame.id)?.micros();
                let target = secondary
                    .timeline_model
                    .presentation
                    .tracks()
                    .filter(|track| track.kind == origin.kind && !track.local_clock)
                    .filter_map(|track| track.nearest(at))
                    .min_by_key(|p| (p.at.abs_diff(at), p.id))?;
                (
                    EntityAnchor::Frame(target.id),
                    i128::from(target.at) - i128::from(at),
                )
            }
            SyncMode::Dts => {
                let target =
                    other.frame(other.nearest_decode_time_for(frame.dts_ms, Some(frame.kind))?)?;
                (
                    EntityAnchor::Frame(target.id),
                    (i128::from(target.dts_ms) - i128::from(frame.dts_ms)) * 1000,
                )
            }
            SyncMode::ArrivalUs => {
                let packet = primary
                    .inspected_packet()
                    .or_else(|| frame.packet_ids.first().copied())?;
                let arrival = primary.session.packet(packet)?.arrival_us;
                let target = other.nearest_arrival_packet(arrival, Some(frame.kind))?;
                (
                    EntityAnchor::Packet(target.id),
                    i128::from(target.arrival_us) - i128::from(arrival),
                )
            }
        };
        Some(ComparisonMatch { anchor, delta })
    }

    pub(super) fn sync_secondary_if_linked(&mut self, effects: &mut Vec<AppEffect>) {
        self.swapped = self.current_swap();
        if let Some(target) = self.comparison_match()
            && let Some(sid) = self.secondary_tab
            && let Some(tab) = self.tab_by_id_mut(sid)
            && tab.selection.anchor != target.anchor
        {
            effects.extend(tab.select_anchor(target.anchor, false));
        }
    }
}

#[cfg(test)]
mod tests {
    use analyzer_core::{
        AnalysisSession, ByteSource, InputFormat, SessionBuilder, SessionOrigin, demo, ingest,
    };

    use super::*;
    use crate::{AppCommand, SyncLink};

    #[test]
    fn swapping_sources_keeps_the_pair_and_stage_until_the_next_seek() {
        let a = AnalysisSession::from_bytes("a.flv", demo::build_demo_flv_bytes(), None).unwrap();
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
        let b = SessionBuilder::new(InputFormat::Flv, SessionOrigin::LiveTransport)
            .snapshot(source, &mut draft);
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
