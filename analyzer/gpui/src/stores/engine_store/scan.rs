//! One opt-in scan at a time. Seeking invalidates work in flight, but a
//! completed range stays available while following links on the same track.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use analyzer_app::{DecodeGen, SessionId, SessionState, StageDataKind};
use analyzer_core::{FrameId, SourceId, TrackId};
use analyzer_decode::{BlockRect, DecodeState};
use analyzer_runtime::reference_scan::{ReferenceScan, scan_references};
use gpui::Context;

use super::EngineStore;

/// An indexed candidate list is useful even without measured block usage.
pub(crate) fn can_scan_references(session: &analyzer_core::AnalysisSession, id: FrameId) -> bool {
    crate::playback()
        .video_probes(session, id)
        .is_some_and(analyzer_playback::VideoProbes::supports_references)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Scope {
    tab: SessionId,
    source: SourceId,
    revision: u64,
    track: TrackId,
}

impl Scope {
    fn matches(self, tab: &SessionState) -> bool {
        tab.id == self.tab
            && tab.session.source_id == self.source
            && (tab.session.revision == self.revision
                || tab.session.extends_revision(self.revision))
            && matches!(tab.stage_data, StageDataKind::Video { frame_id, .. }
                if tab.session.frame(frame_id).is_some_and(|f| f.track_id == self.track))
    }
}

pub(super) struct Pending {
    scope: Scope,
    anchor: FrameId,
    generation: DecodeGen,
    stop: Arc<AtomicBool>,
    discard: bool,
    previous: Option<ReferenceScan>,
}

impl Pending {
    fn matches(&self, tab: &SessionState) -> bool {
        self.scope.matches(tab)
            && self.generation == tab.decode_gen
            && matches!(tab.stage_data, StageDataKind::Video { frame_id, .. } if frame_id == self.anchor)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) enum ScanState {
    #[default]
    Idle,
    Running(Pending),
    Ready(Scope, ReferenceScan),
}

impl ScanState {
    fn begin(
        &mut self,
        tab: &SessionState,
        anchor: FrameId,
        region: Option<BlockRect>,
    ) -> Option<Arc<AtomicBool>> {
        if matches!(self, Self::Running(_))
            || !matches!(tab.stage_data, StageDataKind::Video { frame_id, .. } if frame_id == anchor)
            || !can_scan_references(&tab.session, anchor)
        {
            return None;
        }
        let scope = Scope {
            tab: tab.id,
            source: tab.session.source_id,
            revision: tab.session.revision,
            track: tab.session.frame(anchor)?.track_id,
        };
        // An identical refresh keeps the confirmed-only filter and both
        // ordering lanes backed by the last published evidence until swap.
        let previous = match std::mem::take(self) {
            Self::Ready(owner, scan)
                if owner == scope && scan.anchor == anchor && scan.region == region =>
            {
                Some(scan)
            }
            _ => None,
        };
        let stop = Arc::new(AtomicBool::new(false));
        *self = Self::Running(Pending {
            scope,
            previous,
            anchor,
            generation: tab.decode_gen,
            stop: stop.clone(),
            discard: false,
        });
        Some(stop)
    }

    pub(super) fn clear_source(&mut self) {
        if matches!(self, Self::Running(_)) {
            self.stop(true);
        } else {
            *self = Self::Idle;
        }
    }

    fn stop(&mut self, discard: bool) {
        if let Self::Running(job) = self {
            // Wait for worker acknowledgement before accepting another scan.
            // A manual stop keeps partial evidence. Obsolete work never publishes.
            job.discard |= discard;
            job.stop.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn reconcile(&mut self, tab: &SessionState, comparing_tabs: bool) {
        match self {
            Self::Running(job) if comparing_tabs || !job.matches(tab) => self.stop(true),
            Self::Ready(scope, _) if !scope.matches(tab) => *self = Self::Idle,
            _ => {}
        }
    }

    fn finish(&mut self, tab: &SessionState, comparing_tabs: bool, scan: ReferenceScan) {
        self.reconcile(tab, comparing_tabs);
        if let Self::Running(job) = std::mem::take(self)
            && !job.discard
            && job.anchor == scan.anchor
        {
            *self = Self::Ready(job.scope, scan);
        }
    }
}

impl EngineStore {
    pub(crate) fn active_reference_scan(&self) -> Option<&ReferenceScan> {
        match &self.scan {
            ScanState::Ready(scope, result) if scope.matches(self.active_tab()) => Some(result),
            ScanState::Running(job) if !job.discard && job.matches(self.active_tab()) => {
                job.previous.as_ref()
            }
            _ => None,
        }
    }

    pub(crate) fn scan_running(&self) -> bool {
        matches!(self.scan, ScanState::Running(_))
    }

    pub(crate) fn scan_stopping(&self) -> bool {
        matches!(&self.scan, ScanState::Running(job) if job.stop.load(Ordering::Relaxed))
    }

    pub(crate) fn scan_cell(&self, locked: Option<(u32, u32)>) -> Option<BlockRect> {
        let (x, y) = locked?;
        let DecodeState::Ready(frame) = self.active_decode_state()? else {
            return None;
        };
        Some(frame.blocks.as_ref()?.prediction_at(x, y)?.cell)
    }

    pub(crate) fn scan_gop(
        &mut self,
        anchor: FrameId,
        region: Option<BlockRect>,
        cx: &mut Context<Self>,
    ) {
        if self.engine.secondary_tab().is_some() {
            return;
        }
        let tab = self.engine.active_tab();
        let Some(stop) = self.scan.begin(tab, anchor, region) else {
            return;
        };
        let session = tab.session.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    scan_references(crate::playback(), &session, anchor, region, || {
                        stop.load(Ordering::Relaxed)
                    })
                })
                .await;
            let _ = this.update(cx, |store, cx| {
                if let Some(tab) = store.engine.try_active_tab() {
                    store
                        .scan
                        .finish(tab, store.engine.secondary_tab().is_some(), result);
                } else {
                    store.scan = ScanState::Idle;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn stop_scan(&mut self, cx: &mut Context<Self>) {
        self.scan.stop(false);
        cx.notify();
    }

    pub(crate) fn clear_scan(&mut self, cx: &mut Context<Self>) {
        if self.scan_running() {
            self.scan.stop(true);
        } else {
            self.scan = ScanState::Idle;
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use analyzer_app::{AppCommand, PreparedSession};
    use analyzer_inputs::{ByteSource, EntityAnchor, SessionBuilder, SessionOrigin, ingest};

    use super::*;

    fn fixture() -> (
        SessionBuilder,
        ByteSource,
        analyzer_inputs::ingest::IngestDraft,
        EngineStore,
    ) {
        let bytes = include_bytes!("../../../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("translation.h265", bytes.as_slice().into());
        let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
        let mut builder = SessionBuilder::new(
            analyzer_inputs::formats::HEVC_ANNEX_B,
            SessionOrigin::LiveTransport,
        );
        let session = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let mut store =
            EngineStore::new(vec![("test".into(), None, PreparedSession::new(session))]);
        select(&mut store, FrameId(3));
        (builder, source, draft, store)
    }

    fn select(store: &mut EngineStore, frame: FrameId) {
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(frame)));
        store.scan.reconcile(store.engine.active_tab(), false);
    }

    #[test]
    fn vvc_lists_candidates_but_cannot_start_a_block_usage_scan() {
        use analyzer_app::ReferenceScope;
        let bytes = include_bytes!("../../../../../codec/vvc/tests/vvenc-b.vvc");
        let session =
            analyzer_inputs::Inputs::from_bytes("vvenc-b.vvc", bytes.as_slice().into(), None)
                .unwrap();
        let mut store =
            EngineStore::new(vec![("vvenc".into(), None, PreparedSession::new(session))]);
        let (location, trigger) = store.active_tab().video_location("display:3").unwrap();
        let (_, producer) = store.active_tab().video_location("picture:1").unwrap();
        store.engine.reduce(AppCommand::Locate(location));
        let window = store.reference_window(None).unwrap();
        assert_ne!(trigger.frame, producer.frame);
        assert_eq!(window.graph.frame, producer.frame);
        assert!(window.count(false) > 0);
        assert!(!window.can_scan);
        assert_eq!(
            window.scope(Some(ReferenceScope::Block)),
            ReferenceScope::Block
        );
        assert_eq!(
            window.scope(Some(ReferenceScope::Gop)),
            ReferenceScope::Picture
        );
        assert!(
            store
                .scan
                .begin(store.engine.active_tab(), trigger.frame, None)
                .is_none()
        );
        assert!(!store.scan_running());
    }

    #[test]
    fn scan_survives_following_links_and_appends_but_not_late_damage() {
        let (mut builder, source, mut draft, mut store) = fixture();
        let anchor = FrameId(3);
        store
            .scan
            .begin(store.engine.active_tab(), anchor, None)
            .unwrap();
        let result = scan_references(
            crate::playback(),
            &store.active_tab().session,
            anchor,
            None,
            || false,
        );
        store.engine.active_tab_mut().session = Arc::new(
            builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap(),
        );
        store.scan.finish(store.engine.active_tab(), false, result);
        assert_eq!(
            store.active_reference_scan().unwrap().users(anchor),
            &[FrameId(4), FrameId(5)]
        );
        select(&mut store, FrameId(4));
        assert!(
            store
                .active_reference_scan()
                .unwrap()
                .users(FrameId(4))
                .is_empty()
        );
        draft.frames[3].is_corrupted = true;
        builder.reset_diagnostics();
        builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        store.engine.active_tab_mut().session =
            Arc::new(builder.snapshot_appended(source, &mut draft).unwrap());
        store.scan.reconcile(store.engine.active_tab(), false);
        assert!(store.active_reference_scan().is_none());
    }

    #[test]
    fn refresh_keeps_matching_results_until_the_replacement_is_published() {
        let (_, _, _, mut store) = fixture();
        let anchor = FrameId(3);
        let scan = |store: &EngineStore, cancel| {
            scan_references(
                crate::playback(),
                &store.active_tab().session,
                anchor,
                None,
                || cancel,
            )
        };
        store
            .scan
            .begin(store.engine.active_tab(), anchor, None)
            .unwrap();
        let completed = scan(&store, false);
        store
            .scan
            .finish(store.engine.active_tab(), false, completed);
        let users = [FrameId(4), FrameId(5)];
        assert_eq!(store.active_reference_scan().unwrap().users(anchor), users);

        store
            .scan
            .begin(store.engine.active_tab(), anchor, None)
            .unwrap();
        assert!(store.scan_running());
        assert_eq!(store.active_reference_scan().unwrap().users(anchor), users);
        store.scan.stop(false);
        let stopped = scan(&store, true);
        store.scan.finish(store.engine.active_tab(), false, stopped);
        let replacement = store.active_reference_scan().unwrap();
        assert!(replacement.cancelled);
        assert!(replacement.users(anchor).is_empty());
    }

    #[test]
    fn refresh_never_reuses_evidence_for_a_different_region_or_anchor() {
        for (next, region) in [
            (
                FrameId(3),
                Some(BlockRect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                }),
            ),
            (FrameId(4), None),
        ] {
            let (_, _, _, mut store) = fixture();
            let anchor = FrameId(3);
            store
                .scan
                .begin(store.engine.active_tab(), anchor, None)
                .unwrap();
            let completed = scan_references(
                crate::playback(),
                &store.active_tab().session,
                anchor,
                None,
                || false,
            );
            store
                .scan
                .finish(store.engine.active_tab(), false, completed);
            select(&mut store, next);
            assert!(store.active_reference_scan().is_some());
            store
                .scan
                .begin(store.engine.active_tab(), next, region)
                .unwrap();
            assert!(store.active_reference_scan().is_none());
        }
    }

    #[test]
    fn entering_tab_comparison_before_publication_discards_the_scan() {
        let (_, _, _, mut store) = fixture();
        let anchor = FrameId(3);
        let stop = store
            .scan
            .begin(store.engine.active_tab(), anchor, None)
            .unwrap();
        let result = scan_references(
            crate::playback(),
            &store.active_tab().session,
            anchor,
            None,
            || false,
        );
        store.scan.finish(store.engine.active_tab(), true, result);
        assert!(stop.load(Ordering::Relaxed));
        assert!(store.active_reference_scan().is_none());
        assert!(!store.scan_running());
    }

    #[test]
    fn manual_stop_publishes_partial_evidence_but_seek_and_return_rejects_a_late_reply() {
        let (_, _, _, mut store) = fixture();
        let anchor = FrameId(3);
        let stop = store
            .scan
            .begin(store.engine.active_tab(), anchor, None)
            .unwrap();
        store.scan.stop(false);
        assert!(store.scan_stopping());
        let partial = scan_references(
            crate::playback(),
            &store.active_tab().session,
            anchor,
            None,
            || stop.load(Ordering::Relaxed),
        );
        store.scan.finish(store.engine.active_tab(), false, partial);
        assert!(store.active_reference_scan().unwrap().cancelled);
        let old = store
            .scan
            .begin(store.engine.active_tab(), anchor, None)
            .unwrap();
        let result = scan_references(
            crate::playback(),
            &store.active_tab().session,
            anchor,
            None,
            || false,
        );
        select(&mut store, FrameId(4));
        select(&mut store, anchor);
        assert!(store.active_reference_scan().is_none());
        assert!(old.load(Ordering::Relaxed));
        assert!(
            store
                .scan
                .begin(store.engine.active_tab(), anchor, None)
                .is_none()
        );
        store.scan.finish(store.engine.active_tab(), false, result);
        assert!(store.active_reference_scan().is_none());
        assert!(!store.scan_running());
    }
}
