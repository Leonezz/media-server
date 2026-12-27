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
use analyzer_playback::DecodeState;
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

    fn clear(&mut self, cx: &mut App) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(image) = self.image.take() {
            cx.drop_image(image, None);
        }
    }
}

pub(crate) struct VideoPreview {
    engine: Entity<EngineStore>,
    // Keep the slot until the background cursor acknowledges cancellation.
    run: Option<Run>,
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
        })
        .detach();
        cx.on_release(|this, cx| {
            if let Some(run) = &mut this.run {
                run.clear(cx);
            }
        })
        .detach();
        Self { engine, run: None }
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
        run.clear(cx);
        if Target::current(self.engine.read(cx)) == Some(target) {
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
                }
            });
        }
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

    #[test]
    fn av2_preview_pause_commits_the_exact_display_in_a_shared_trigger() {
        use analyzer_app::{AppCommand, PreparedSession};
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
