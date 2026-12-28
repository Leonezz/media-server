use super::super::viewport::ReferenceViewport;
use super::*;
use analyzer_app::{
    ReferenceGraph, ReferenceProbe, ReferenceScope, VideoPin, project_reference_graph,
};
use analyzer_core::{ReferenceSource, SubUnitId};

/// These are the exact endpoints shown on the stage. Page selection,
/// preview decoding and the arrows all consume the same snapshot.
pub(crate) struct ReferenceWindow<'a> {
    pub graph: ReferenceGraph<'a>,
    pub can_scan: bool,
    pub can_probe: bool,
    pub view: ReferenceViewport,
    pub users: Option<&'a [FrameId]>,
}

impl ReferenceWindow<'_> {
    pub const PAGE: usize = 4;

    /// A spatial CU field proves a list choice at the locked position.
    /// It cannot drive the interactive prediction overlay or a GOP scan.
    pub fn supports_probe(tab: &SessionState) -> bool {
        tab.video_producer()
            .and_then(|id| crate::playback().video_probes(&tab.session, id))
            .is_some_and(|probes| {
                probes.supports_references()
                    || probes == analyzer_playback::VideoProbes::CodingUnits
            })
    }

    pub fn scope(&self, requested: Option<ReferenceScope>) -> ReferenceScope {
        match requested {
            Some(ReferenceScope::Block) if self.can_probe => ReferenceScope::Block,
            Some(ReferenceScope::Gop) if self.can_scan => ReferenceScope::Gop,
            _ => ReferenceScope::Picture,
        }
    }

    pub fn count(&self, right: bool) -> usize {
        if right {
            self.users.map_or(self.graph.dependents.len(), <[_]>::len)
        } else {
            self.graph
                .slice()
                .map_or(0, |s| s.lists[0].len() + s.lists[1].len())
        }
    }

    pub fn page_range(page: usize, count: usize) -> std::ops::Range<usize> {
        let start = page.min(count.saturating_sub(1) / Self::PAGE) * Self::PAGE;
        start..start.saturating_add(Self::PAGE).min(count)
    }

    pub fn range(&self, right: bool) -> std::ops::Range<usize> {
        Self::page_range(self.view.pages[usize::from(right)], self.count(right))
    }

    pub fn reference(&self, ordinal: usize) -> Option<(ReferenceSlot, ReferenceSource)> {
        ReferenceSlot::at_ordinal(self.graph.slice_index?, self.graph.slice()?, ordinal)
    }

    pub fn dependent(&self, index: usize) -> Option<(FrameId, Option<SubUnitId>)> {
        if let Some(ids) = self.users {
            return Some((*ids.get(index)?, None));
        }
        let (id, slice) = self.graph.dependent_target(index)?;
        Some((id, Some(slice)))
    }

    pub fn pictures(&self) -> Vec<FrameId> {
        let mut ids = vec![self.graph.frame];
        ids.extend(
            self.range(false)
                .filter_map(|i| self.reference(i)?.1.frame_id()),
        );
        ids.extend(
            self.range(true)
                .filter_map(|i| self.dependent(i).map(|p| p.0)),
        );
        // A frame can occupy several slots. Decode only once, in source order.
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

impl EngineStore {
    pub(crate) fn reference_window(
        &self,
        viewport: Option<ReferenceViewport>,
    ) -> Option<ReferenceWindow<'_>> {
        let tab = self.engine.try_active_tab()?;
        let frame_id = tab.video_producer()?;
        let can_scan = can_scan_references(&tab.session, frame_id);
        let can_probe = ReferenceWindow::supports_probe(tab);
        let mut graph =
            project_reference_graph(&tab.session, frame_id, &tab.selection.lineage_stack)?;
        if can_probe
            && let Some((x, y)) = tab.video_focus.probe
            && tab.video_focus.graph == Some(ReferenceScope::Block)
            && let Some(DecodeState::Ready(frame)) = self.active_decode_state()
            && let Some(slice) = frame.blocks.as_ref().and_then(|b| {
                let map = b.for_component(self.prediction_component((x, y)));
                let probe = ReferenceProbe::at(map, x, y)?;
                if map.coding_units().is_some()
                    && let Some(pin) = tab
                        .video_focus
                        .comparison
                        .and_then(VideoComparison::reference)
                {
                    return Some(pin.slice);
                }
                Some(probe.slice_index())
            })
            && slice < graph.picture.slices.len()
        {
            graph.slice_index = Some(slice);
        } else if graph.slice_index.is_none() && graph.picture.slices.len() == 1 {
            graph.slice_index = Some(0);
        }
        let slice = graph.slice().map(|s| s.sub_unit_id);
        let view = viewport
            .filter(|v| v.source == tab.session.source_id)
            .unwrap_or_else(|| ReferenceViewport::new(tab.session.source_id, frame_id, slice))
            .follow(frame_id, slice);
        let users = if !can_scan || view.show_all_candidates {
            None
        } else if let Some(scan) = self.active_reference_scan() {
            Some(scan.users(frame_id))
        } else {
            self.scan_running().then_some(&[][..])
        };
        Some(ReferenceWindow {
            graph,
            can_scan,
            can_probe,
            view,
            users,
        })
    }
}

/// Exactly one auxiliary picture. A manual pin needs no prediction metadata
/// and remains valid while the current picture advances on the same track.
pub(super) struct FramePair {
    primary: DecodeKey,
    source: SourceId,
    revision: u64,
    pub(super) comparison: VideoComparison,
    target: VideoPin,
    frame: Option<DisplayFrame>,
}

impl FramePair {
    fn current(&self, tab: &SessionState, channel: ChannelView) -> bool {
        self.primary.mode == DecodeMode::Video(channel)
            && match self.comparison {
                VideoComparison::Reference(_) => matches_target(tab, self.primary),
                VideoComparison::Pinned(_) => self.primary.session_id == tab.id,
            }
            && tab.comparison_target(self.comparison) == Some(self.target)
            && self.source == tab.session.source_id
            && (self.revision == tab.session.revision
                || tab.session.extends_revision(self.revision))
    }

    fn key(&self) -> DecodeKey {
        DecodeKey {
            selection: self.target.selection,
            frame_id: self.target.frame,
            ..self.primary
        }
    }
}

pub(crate) struct PairView<'a> {
    pub comparison: VideoComparison,
    pub target: FrameId,
    pub state: Option<&'a DecodeState>,
    pub image: Option<&'a Arc<RenderImage>>,
}

impl EngineStore {
    /// No selected pair, or the selected target with a pending/decoded preview.
    /// Repainting and moving the probe never schedule work.
    pub(crate) fn active_pair(&self) -> Option<PairView<'_>> {
        let pair = self.pair.as_ref()?;
        if self.engine.secondary_tab().is_some()
            || !pair.current(self.active_tab(), self.active_channel_view())
            || !matches!(self.active_decode_state(), Some(DecodeState::Ready(_)))
        {
            return None;
        }
        if matches!(pair.comparison, VideoComparison::Pinned(pin) if Some(pin) == self.active_tab().current_video_pin())
        {
            return None;
        }
        let frame = pair.frame.as_ref();
        Some(PairView {
            comparison: pair.comparison,
            target: pair.target.frame,
            state: frame.map(|f| &*f.picture.state),
            image: frame.and_then(|f| f.image.as_ref()),
        })
    }

    pub fn compare_reference(&mut self, slot: ReferenceSlot, cx: &mut Context<Self>) {
        if matches!(self.active_decode_state(), Some(DecodeState::Ready(_))) {
            self.engine.reduce(AppCommand::SetVideoComparison(Some(
                VideoComparison::Reference(slot),
            )));
            self.reconcile_pair(cx);
            cx.notify();
        }
    }

    pub(super) fn take_pair(&mut self) -> Option<FramePair> {
        let pair = self.pair.take()?;
        self.pair_decode.close(pair.primary.session_id);
        Some(pair)
    }

    pub(super) fn pair_is_stale(&self) -> bool {
        self.pair.as_ref().is_some_and(|pair| {
            self.engine.secondary_tab().is_some()
                || !pair.current(self.active_tab(), self.active_channel_view())
        })
    }

    /// Back, switching tabs and delayed decodes can all change which target
    /// should be visible. Repaint and hover never enqueue a replay.
    pub(super) fn reconcile_pair(&mut self, cx: &mut Context<Self>) {
        let mode = self.active_tab().video_focus.comparison;
        if self.pair_is_stale() || (self.pair.is_some() && mode.is_none()) {
            self.release_pair(cx);
        }
        let Some(mode) = mode else { return };
        if self.engine.secondary_tab().is_some()
            || self
                .pair
                .as_ref()
                .is_some_and(|pair| pair.comparison == mode)
        {
            return;
        }
        // Don't keep a previous pin visible while the replacement is loading.
        let Some(primary) = self.frame_for(self.active_tab()) else {
            self.release_pair(cx);
            return;
        };
        if !matches!(&*primary.picture.state, DecodeState::Ready(_))
            || matches!(mode, VideoComparison::Pinned(pin) if Some(pin) == self.active_tab().current_video_pin())
            || self.active_tab().comparison_target(mode).is_none()
        {
            self.release_pair(cx);
            return;
        }
        self.request_pair(primary.key, mode, cx);
    }

    pub(super) fn release_pair(&mut self, cx: &mut Context<Self>) {
        if let Some(pair) = self.take_pair() {
            for image in pair.frame.into_iter().flat_map(DisplayFrame::images) {
                cx.drop_image(image, None);
            }
            cx.notify();
        }
    }

    pub(super) fn request_pair(
        &mut self,
        primary: DecodeKey,
        comparison: VideoComparison,
        cx: &mut Context<Self>,
    ) {
        for image in self
            .queue_pair(primary, comparison)
            .into_iter()
            .flat_map(DisplayFrame::images)
        {
            cx.drop_image(image, None);
        }
        self.start_pair(cx);
        cx.notify();
    }

    pub(super) fn queue_pair(
        &mut self,
        primary: DecodeKey,
        comparison: VideoComparison,
    ) -> Option<DisplayFrame> {
        if self.engine.secondary_tab().is_some() {
            return None;
        }
        let tab = self.engine.active_tab();
        let target = tab.comparison_target(comparison)?;
        let DecodeMode::Video(channel) = primary.mode else {
            return None;
        };
        if let Some(pair) = &mut self.pair
            && pair.current(tab, channel)
            && pair.target == target
        {
            pair.comparison = comparison;
            return None;
        }
        let pair = FramePair {
            primary,
            source: tab.session.source_id,
            revision: tab.session.revision,
            comparison,
            target,
            frame: None,
        };
        let old = self.pair.take().and_then(|pair| pair.frame);
        self.pair_decode.enqueue(
            pair.key(),
            tab.session.clone(),
            old.as_ref().map(|frame| frame.picture.clone()),
        );
        self.pair = Some(pair);
        old
    }

    fn start_pair(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.pair_decode.next_reference_job() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_executor()
                .spawn(async move { job.run() })
                .await;
            let _ = this.update(cx, |store, cx| {
                if let Some(DecodeOutput::Video(result)) = store.pair_decode.finish(done)
                    && store.publish_pair(result)
                {
                    cx.notify();
                }
                store.start_pair(cx);
            });
        })
        .detach();
    }

    pub(super) fn publish_pair(&mut self, result: RenderedPicture) -> bool {
        #[cfg(feature = "diagnostics")]
        let publish = crate::diagnostics::publish(result.key, true);
        if self.engine.secondary_tab().is_some() {
            return false;
        }
        let channel = self.active_channel_view();
        let Some(pair) = &mut self.pair else {
            return false;
        };
        if pair.key() != result.key
            || !pair.current(self.engine.active_tab(), channel)
            || pair.frame.is_some()
        {
            return false;
        }
        // An auxiliary result must never acknowledge the primary decode or change selection.
        pair.frame = Some(DisplayFrame::new(result));
        #[cfg(feature = "diagnostics")]
        publish.record("accepted", true);
        true
    }
}
