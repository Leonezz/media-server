//! One pull-based video transport per workbench. A tick changes the preview
//! and playhead only. Pause/end commits one selection to the analysis engine.

use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use analyzer_app::{
    AnalysisView, DecodeGen, SessionId, StageDataKind, VideoStep, messages::Notice,
};
use analyzer_core::{FrameId, SourceId, TrackId};
use analyzer_playback::{ChannelView, DecodeState, VideoSelection};
use analyzer_runtime::video_preview::{PreviewCursor, PreviewError, WINDOW};
use gpui::{App, Context, Entity, RenderImage};
use rust_i18n::t;
use yams_diagnostics::{Diagnostic, log_failure};

use super::{EngineStore, engine_store::render_image};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    session: SessionId,
    source: SourceId,
    revision: u64,
    generation: DecodeGen,
    track: TrackId,
    anchor: VideoStep,
}

impl Target {
    fn current(store: &EngineStore) -> Option<Self> {
        let tab = store.engine.try_active_tab()?;
        let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
            return None;
        };
        if tab.analysis_view != AnalysisView::Video
            || tab.media_gap()
            || store.engine.secondary_tab().is_some()
            || tab.video_focus.comparison.is_some()
            || (tab.live.is_live && tab.live.following && !tab.live.paused)
        {
            return None;
        }
        Some(Self {
            session: tab.id,
            source: tab.session.source_id,
            revision: tab.session.revision,
            generation: tab.decode_gen,
            track: tab.session.frame(frame_id)?.track_id,
            anchor: VideoStep::at_selection(&tab.session, frame_id, tab.decode_selection),
        })
    }

    fn pending_rgb(store: &EngineStore) -> Option<Self> {
        let target = Self::current(store)?;
        (target.awaiting_rgb(store.active_tab(), store.active_channel_view())
            && store.active_decode_state().is_none())
        .then_some(target)
    }

    fn awaiting_rgb(self, tab: &analyzer_app::SessionState, channel: ChannelView) -> bool {
        channel == ChannelView::Rgb
            && (tab.decode_selection == self.anchor.selection
                || (tab.decode_selection == VideoSelection::Default
                    && self.anchor.selection.is_record_preview(&tab.session, self.anchor.id)))
            // A continuation can share the same decode as its first field.
            && tab.selection.selected_frame == Some(self.anchor.id)
            && tab.pending_decode_frame == Some(self.anchor.id)
    }
}

// Only the viewport may borrow this image while the selected picture is
// being reconstructed. It carries no native planes or inspection results.
struct PausedImage {
    target: Target,
    image: Arc<RenderImage>,
}

impl PausedImage {
    fn current(&self, store: &EngineStore) -> bool {
        Target::pending_rgb(store) == Some(self.target)
    }

    fn take_stale(slot: &mut Option<Self>, store: &EngineStore) -> Option<Arc<RenderImage>> {
        slot.take_if(|paused| !paused.current(store))
            .map(|paused| paused.image)
    }
}

struct Run {
    target: Target,
    shown: VideoStep,
    image: Option<Arc<RenderImage>>,
    stop: Arc<AtomicBool>,
}

impl Run {
    fn active(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }

    fn stop(
        &mut self,
        pending: Option<Target>,
        release: impl FnOnce(Arc<RenderImage>),
    ) -> Option<PausedImage> {
        self.stop.store(true, Ordering::Relaxed);
        let image = self.image.take()?;
        if let Some(target) = pending
            && target.anchor != self.target.anchor
            && target.generation > self.target.generation
            && target
                == (Target {
                    anchor: self.shown,
                    generation: target.generation,
                    ..self.target
                })
        {
            return Some(PausedImage { target, image });
        }
        release(image);
        None
    }

    fn clear(&mut self, cx: &mut App) {
        self.stop(None, |image| cx.drop_image(image, None));
    }
}

pub(crate) struct VideoPreview {
    engine: Entity<EngineStore>,
    // Keep the slot until the background cursor acknowledges cancellation.
    run: Option<Run>,
    paused: Option<PausedImage>,
}

fn interval(from: VideoStep, to: VideoStep) -> Duration {
    match (from.at, to.at) {
        (Some(a), Some(b)) => Duration::from_micros(b.saturating_sub(a).max(0) as u64),
        _ => Duration::from_millis(100),
    }
}

impl VideoPreview {
    pub(crate) fn new(engine: Entity<EngineStore>, cx: &mut Context<Self>) -> Self {
        cx.observe(&engine, |this, engine, cx| {
            if let Some(run) = &mut this.run
                && run.active()
                && Target::current(engine.read(cx)) != Some(run.target)
            {
                run.clear(cx);
                cx.notify();
            }
            if let Some(image) = PausedImage::take_stale(&mut this.paused, engine.read(cx)) {
                cx.drop_image(image, None);
                cx.notify();
            }
        })
        .detach();
        cx.on_release(|this, cx| {
            if let Some(run) = &mut this.run {
                run.clear(cx);
            }
            this.clear_paused(cx);
        })
        .detach();
        Self {
            engine,
            run: None,
            paused: None,
        }
    }

    fn clear_paused(&mut self, cx: &mut App) {
        if let Some(paused) = self.paused.take() {
            cx.drop_image(paused.image, None);
        }
    }

    pub(crate) fn paused_image(&self, store: &EngineStore) -> Option<Arc<RenderImage>> {
        let paused = self.paused.as_ref()?;
        paused.current(store).then(|| paused.image.clone())
    }

    pub(crate) fn shown(&self) -> Option<VideoStep> {
        self.run
            .as_ref()
            .filter(|run| run.active())
            .map(|run| run.shown)
    }

    pub(crate) fn image(&self) -> Option<Arc<RenderImage>> {
        self.run.as_ref()?.image.clone()
    }

    pub(crate) fn disabled(&self, cx: &App) -> Option<Cow<'static, str>> {
        if let Some(run) = &self.run {
            return (!run.active()).then(|| t!("stopping"));
        }
        let store = self.engine.read(cx);
        if Target::current(store).is_none() {
            return Some(t!("video_play_single"));
        }
        if !store.active_display_only()
            && !matches!(store.active_decode_state(), Some(DecodeState::Ready(_)))
        {
            return Some(t!("video_play_wait"));
        }
        None
    }

    fn finish(&mut self, error: Option<(FrameId, PreviewError)>, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_mut().filter(|r| r.active()) else {
            return;
        };
        let (target, shown) = (run.target, run.shown);
        let pending = if Target::current(self.engine.read(cx)) == Some(target) {
            self.engine.update(cx, |store, cx| {
                if shown != target.anchor
                    && let Some(command) = shown.command(&store.active_tab().session)
                {
                    store.dispatch(command, None, cx);
                }
                if let Some((id, error)) = error {
                    log_failure!(
                        WARN,
                        "analyzer.video_playback",
                        &error,
                        error.diagnostic_or("video.playback"),
                        "Video preview stopped",
                        tab_id = target.session.0,
                        track_id = target.track.0,
                        frame_id = id.0
                    );
                    let message = Notice::new(|locale| {
                        t!(
                            "video_play_error",
                            locale = locale,
                            frame = id.0,
                            reason = error
                        )
                        .into_owned()
                    });
                    store.engine.set_status(message, true);
                    cx.notify();
                    return None;
                }
                // Selection installs a new generation. Bind to that exact
                // request, never to the generation from the start of playback.
                Target::pending_rgb(store)
            })
        } else {
            None
        };
        self.paused = run.stop(pending, |image| cx.drop_image(image, None));
        cx.notify();
    }

    pub(crate) fn toggle(&mut self, cx: &mut Context<Self>) -> bool {
        if self.disabled(cx).is_some() {
            return false;
        }
        if self.run.is_some() {
            self.finish(None, cx);
            return true;
        }
        let store = self.engine.read(cx);
        let Some(target) = Target::current(store) else {
            return false;
        };
        let tab = store.active_tab();
        let session = tab.session.clone();
        let start = target.anchor;
        // Play from the start if the last display is selected.
        let mut after = tab
            .video_steps(target.track, Some(start))
            .next()
            .map(|_| start);
        self.clear_paused(cx);
        let stop = Arc::new(AtomicBool::new(false));
        self.run = Some(Run {
            target,
            stop: stop.clone(),
            shown: start,
            image: None,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut cursor = PreviewCursor::new(crate::playback(), session);
            let mut deadline = Instant::now();
            let mut failure = None;
            while !stop.load(Ordering::Relaxed) {
                let Ok(Some(mut steps)) = this.update(cx, |preview, cx| {
                    let store = preview.engine.read(cx);
                    (Target::current(store) == Some(target)).then(|| {
                        store
                            .active_tab()
                            .video_steps(target.track, after)
                            .take(WINDOW)
                            .collect::<Vec<_>>()
                    })
                }) else {
                    break;
                };
                if steps.is_empty() {
                    break;
                }
                let next = steps.remove(0);
                let wait = after.map_or(Duration::ZERO, |p| interval(p, next));
                let cancelled = stop.clone();
                let (returned, picture) = cx
                    .background_executor()
                    .spawn(async move {
                        let picture = cursor.picture(next, &steps, &cancelled);
                        (cursor, picture)
                    })
                    .await;
                cursor = returned;
                let image = match picture {
                    Ok(image) => image,
                    Err(PreviewError::Cancelled) => break,
                    Err(error) => {
                        failure = Some((next.id, error));
                        break;
                    }
                };
                // Sleep on the executor. Bound cancellation latency across a
                // long gap, and never burst through a backlog after a slow GOP.
                while !stop.load(Ordering::Relaxed) {
                    let remaining = wait.saturating_sub(deadline.elapsed());
                    if remaining.is_zero() {
                        break;
                    }
                    cx.background_executor()
                        .timer(remaining.min(Duration::from_millis(40)))
                        .await;
                }
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let published = this.update(cx, |preview, cx| {
                    let Some(run) = &mut preview.run else {
                        return false;
                    };
                    if !run.active() || Target::current(preview.engine.read(cx)) != Some(target) {
                        return false;
                    }
                    if let Some(old) = run.image.replace(render_image(image)) {
                        cx.drop_image(old, None);
                    }
                    run.shown = next;
                    cx.notify();
                    true
                });
                if !matches!(published, Ok(true)) {
                    break;
                }
                let now = Instant::now();
                deadline = deadline
                    .checked_add(wait)
                    .filter(|t| now.duration_since(*t) < Duration::from_millis(60))
                    .unwrap_or(now);
                after = Some(next);
            }
            // The window may have been released while awaiting the worker.
            let _ = this.update(cx, |preview, cx| {
                preview.finish(failure, cx);
                preview.run = None;
                cx.notify();
            });
        })
        .detach();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::AppCommand;
    use analyzer_core::EntityAnchor;

    fn select(store: &mut EngineStore, frame: FrameId) {
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(frame)));
    }

    fn playback() -> (EngineStore, Run) {
        playing_from(
            "v.ivf",
            include_bytes!("../../../decode/tests/vp8.ivf"),
            FrameId(0),
        )
    }

    fn playing_from(name: &str, bytes: &'static [u8], start: FrameId) -> (EngineStore, Run) {
        let session = analyzer_inputs::Inputs::from_bytes(name, bytes.into(), None).unwrap();
        let mut store = EngineStore::new(vec![(
            "video".into(),
            None,
            analyzer_app::PreparedSession::new(session),
        )]);
        select(&mut store, start);
        store.engine.active_tab_mut().analysis_view = AnalysisView::Video;
        let target = Target::current(&store).unwrap();
        let tab = store.active_tab();
        let start = target.anchor;
        let shown = tab
            .video_steps(target.track, Some(start))
            .next()
            .or_else(|| tab.video_steps(target.track, None).next())
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut cursor = PreviewCursor::new(
            analyzer_decode::playback(),
            store.active_tab().session.clone(),
        );
        let image = cursor.picture(shown, &[], &stop).unwrap();
        (
            store,
            Run {
                target,
                shown,
                image: Some(render_image(image)),
                stop,
            },
        )
    }

    fn pause(store: &mut EngineStore, run: &mut Run) -> PausedImage {
        select(store, run.shown.id);
        run.stop(Target::pending_rgb(store), |_| {
            panic!("released before analysis")
        })
        .unwrap()
    }

    #[test]
    fn pause_keeps_only_the_display_image_for_the_new_pending_selection() {
        let (mut store, mut run) = playback();
        let image = Arc::downgrade(run.image.as_ref().unwrap());
        let paused = pause(&mut store, &mut run);
        assert!(paused.current(&store));
        assert!(!run.active());
        assert!(run.image.is_none());
        assert_eq!(paused.target.anchor, run.shown);
        assert_ne!(paused.target.generation, run.target.generation);
        assert!(Arc::ptr_eq(&image.upgrade().unwrap(), &paused.image));
        assert!(store.active_decode_state().is_none());
        assert!(store.active_render_image().is_none());
        assert!(store.active_histogram().is_none());
        assert!(store.active_reference_usage().is_none());
        assert!(!store.active_display_only());
        // The asynchronous worker can acknowledge cancellation after pause.
        assert!(run.stop(None, |_| panic!("released twice")).is_none());
        drop(paused);
        assert!(image.upgrade().is_none());
    }

    #[test]
    fn stale_generation_cannot_replace_or_resurrect_the_paused_image() {
        let (mut store, mut run) = playback();
        let paused = pause(&mut store, &mut run);
        let stale = analyzer_app::DecodeSummary {
            session_id: paused.target.session,
            frame_id: paused.target.anchor.id,
            decode_gen: run.target.generation,
            width: 0,
            height: 0,
            corrupted: true,
            error: Some("late error".into()),
        };
        assert!(!store.engine.active_tab_mut().apply_decode_summary(stale));
        assert!(paused.current(&store));
        select(&mut store, FrameId(2));
        assert!(!paused.current(&store));
        select(&mut store, paused.target.anchor.id);
        assert!(Target::pending_rgb(&store).is_some());
        assert!(!paused.current(&store));
    }

    #[test]
    fn selecting_a_continuation_invalidates_the_image_even_with_the_same_decode() {
        let (mut store, mut run) = playing_from(
            "fields.mp4",
            include_bytes!("../../../decode/tests/paff-samples.mp4"),
            FrameId(13),
        );
        let paused = pause(&mut store, &mut run);
        select(&mut store, FrameId(2));
        assert_eq!(
            store.active_tab().selection.selected_frame,
            Some(FrameId(2))
        );
        assert_eq!(
            store.active_tab().pending_decode_frame,
            Some(paused.target.anchor.id)
        );
        assert!(Target::current(&store) == Some(paused.target));
        assert!(!paused.current(&store));
    }

    #[test]
    fn pending_image_is_scoped_to_one_default_rgb_view() {
        let (mut store, mut run) = playback();
        let paused = pause(&mut store, &mut run);
        assert!(
            !paused
                .target
                .awaiting_rgb(store.active_tab(), ChannelView::LumaY)
        );
        let selection = store.active_tab().decode_selection;
        store.engine.active_tab_mut().decode_selection =
            VideoSelection::Action(analyzer_core::presentation::DecodeActionId(0));
        assert!(!paused.current(&store));
        store.engine.active_tab_mut().decode_selection = selection;
        store.engine.active_tab_mut().video_focus.comparison = Some(
            analyzer_app::VideoComparison::Pinned(analyzer_app::VideoPin {
                frame: FrameId(0),
                selection: VideoSelection::Default,
            }),
        );
        assert!(!paused.current(&store));
        store.engine.active_tab_mut().video_focus.comparison = None;
        Arc::make_mut(&mut store.engine.active_tab_mut().session).revision += 1;
        assert!(!paused.current(&store));
    }

    #[test]
    fn cancelled_or_mismatched_pause_releases_once() {
        let (mut store, run) = playback();
        select(&mut store, run.shown.id);
        let target = Target::pending_rgb(&store).unwrap();
        for pending in [
            None,
            Some(Target {
                session: SessionId(target.session.0 + 1),
                ..target
            }),
            Some(Target {
                source: SourceId::allocate(),
                ..target
            }),
            Some(Target {
                revision: target.revision + 1,
                ..target
            }),
            Some(Target {
                generation: run.target.generation,
                ..target
            }),
            Some(Target {
                track: TrackId(target.track.0 + 1),
                ..target
            }),
            Some(Target {
                anchor: VideoStep::at_record(&store.active_tab().session, FrameId(2)),
                ..target
            }),
        ] {
            let mut run = Run {
                image: run.image.clone(),
                stop: Arc::default(),
                ..run
            };
            let mut releases = 0;
            assert!(run.stop(pending, |_| releases += 1).is_none());
            assert!(run.stop(None, |_| releases += 1).is_none());
            assert_eq!(releases, 1);
        }
        // Pause before the first picture arrived has no image to transfer.
        let mut run = Run { image: None, ..run };
        assert!(
            run.stop(Some(target), |_| panic!("nothing to release"))
                .is_none()
        );
    }

    #[test]
    fn native_completion_or_failure_ends_the_preview() {
        use analyzer_runtime::decode::{DecodeKey, DecodeMode, DecodeOutput, DecodeQueue};
        for (decoder, failed) in [
            (analyzer_decode::playback(), false),
            (analyzer_playback::Playback::default(), true),
        ] {
            let (mut store, mut run) = playback();
            let paused = pause(&mut store, &mut run);
            let key = DecodeKey {
                selection: store.active_tab().decode_selection,
                session_id: paused.target.session,
                frame_id: paused.target.anchor.id,
                decode_gen: paused.target.generation,
                mode: DecodeMode::Video(ChannelView::Rgb),
            };
            let mut queue = DecodeQueue::new(decoder);
            queue.enqueue(key, store.active_tab().session.clone(), None);
            let done = queue.next_job(key.session_id).unwrap().run();
            let Some(DecodeOutput::Video(rendered)) = queue.finish(done) else {
                panic!("expected video result")
            };
            let summary = rendered.summary();
            assert_eq!(summary.error.is_some(), failed);
            let image = Arc::downgrade(&paused.image);
            let mut slot = Some(paused);
            assert!(PausedImage::take_stale(&mut slot, &store).is_none());
            assert!(store.engine.active_tab_mut().apply_decode_summary(summary));
            assert!(!slot.as_ref().unwrap().current(&store));
            let retired = PausedImage::take_stale(&mut slot, &store).unwrap();
            assert!(Arc::ptr_eq(&image.upgrade().unwrap(), &retired));
            drop(retired);
            assert!(image.upgrade().is_none());
            assert!(PausedImage::take_stale(&mut slot, &store).is_none());
        }
    }

    #[test]
    fn av2_preview_pause_commits_the_exact_display_in_a_shared_trigger() {
        use analyzer_app::PreparedSession;
        use analyzer_core::presentation::DisplayEventId;

        let bytes = include_bytes!("../../../inputs/tests/svt-av2.ivf");
        let session =
            analyzer_inputs::Inputs::from_bytes("svt.ivf", bytes.as_slice().into(), None).unwrap();
        let mut store = EngineStore::new(vec![(
            "svt.ivf".into(),
            None,
            PreparedSession::new(session),
        )]);
        let (location, _) = store.active_tab().video_location("display:1").unwrap();
        store.engine.reduce(AppCommand::Locate(location));
        let start = Target::current(&store).unwrap();
        assert_eq!(start.anchor.display(), Some(DisplayEventId(1)));
        let tab = store.active_tab();
        let shown = tab
            .video_steps(start.track, Some(start.anchor))
            .next()
            .unwrap();
        assert_eq!(shown.display(), Some(DisplayEventId(2)));
        assert_eq!(shown.id, start.anchor.id);
        let commit = shown.command(&tab.session).unwrap();
        store.engine.reduce(commit);
        let paused = Target::current(&store).unwrap();
        assert_eq!(paused.anchor, shown);
        assert!(paused.awaiting_rgb(store.active_tab(), ChannelView::Rgb));
        assert!(!start.awaiting_rgb(store.active_tab(), ChannelView::Rgb));
        assert_ne!(paused.generation, start.generation);
        store.engine.reduce(AppCommand::NavigateBack);
        assert_eq!(Target::current(&store).unwrap().anchor, start.anchor);
    }

    #[test]
    fn preview_pacing_respects_vfr_ties_and_absent_timestamps() {
        let step = |at| VideoStep {
            id: FrameId(7),
            selection: Default::default(),
            at,
        };
        let start = step(Some(-500));
        assert_eq!(
            interval(start, step(Some(42_789))),
            Duration::from_micros(43_289)
        );
        assert_eq!(interval(start, start), Duration::ZERO);
        assert_eq!(interval(start, step(Some(-600))), Duration::ZERO);
        assert_eq!(interval(step(None), step(None)), Duration::from_millis(100));
    }
}
