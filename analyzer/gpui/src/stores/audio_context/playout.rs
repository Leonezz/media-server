//! A plot owns its opt-in listening pass. A second click, a new window
//! or a closed tab revokes the in-flight job before it can publish.
use super::{Arc, AtomicBool, AudioContextError, AudioContextStore, Context, Ordering};
use analyzer_playback::AudioContext;
use analyzer_runtime::context::{PlayoutPlan, PreparedPlayout};
use yams_diagnostics::{Diagnostic, log_failure};

pub(crate) struct Concealment {
    plan: Arc<PlayoutPlan>,
    state: State,
}

enum State {
    Off,
    Preparing(Pending),
    On(Arc<PreparedPlayout>),
    Failed(AudioContextError),
}

struct Pending(Arc<AtomicBool>);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Concealment {
    pub(super) fn new(plan: PlayoutPlan) -> Self {
        Self {
            plan: Arc::new(plan),
            state: State::Off,
        }
    }

    pub(crate) fn active(&self) -> Option<&Arc<PreparedPlayout>> {
        match &self.state {
            State::On(data) => Some(data),
            _ => None,
        }
    }

    pub(crate) fn preparing(&self) -> bool {
        matches!(self.state, State::Preparing(_))
    }

    pub(crate) fn error(&self) -> Option<&AudioContextError> {
        match &self.state {
            State::Failed(error) => Some(error),
            _ => None,
        }
    }

    pub(super) fn cancel_pending(&mut self) {
        if self.preparing() {
            self.state = State::Off;
        }
    }

    fn toggle(&mut self) -> Option<Arc<AtomicBool>> {
        if self.preparing() || self.active().is_some() {
            self.state = State::Off;
            return None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.state = State::Preparing(Pending(cancel.clone()));
        Some(cancel)
    }

    fn finish(
        &mut self,
        cancel: &Arc<AtomicBool>,
        owner: &Arc<AudioContext>,
        result: Result<PreparedPlayout, AudioContextError>,
    ) -> bool {
        if !matches!(&self.state, State::Preparing(job) if Arc::ptr_eq(&job.0, cancel)) {
            return false;
        }
        self.state = match result {
            Ok(output) if output.belongs_to(owner) => State::On(Arc::new(output)),
            Err(AudioContextError::Cancelled) | Ok(_) => State::Off,
            Err(error) => State::Failed(error),
        };
        true
    }
}

impl AudioContextStore {
    pub(crate) fn toggle_concealment(&mut self, cx: &mut Context<Self>) {
        let Some((target, _)) = self.active_plot(cx) else {
            return;
        };
        let Some(mode) = self.plot.as_mut().and_then(|p| p.playout.as_mut()) else {
            return;
        };
        let job = mode.toggle().map(|flag| (flag, mode.plan.clone()));
        self.stop_preview();
        cx.notify();
        let Some((cancel, plan)) = job else { return };
        let session = self.engine.read(cx).active_tab().session.clone();
        cx.spawn(async move |this, cx| {
            let flag = cancel.clone();
            let result = cx
                .background_executor()
                .spawn(async move { plan.prepare(&session, &flag) })
                .await;
            let _ = this.update(cx, |store, cx| {
                let Some(plot) = &mut store.plot else { return };
                let Some(mode) = &mut plot.playout else {
                    return;
                };
                if !mode.finish(&cancel, &plot.data, result) {
                    return;
                }
                if let Some(error) = mode.error() {
                    log_failure!(
                        WARN,
                        "analyzer.audio_playout",
                        error,
                        error.diagnostic_or("audio.playout"),
                        "Could not prepare audio concealment",
                        tab_id = target.tab.0,
                        track_id = target.track.0,
                        frame_id = target.anchor.0
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stores::audio_context::{ContextPlot, missing_opus_frame};
    use crate::stores::engine_store::render_image;
    use crate::views::audio::context::spectrogram_image;
    use analyzer_runtime::context::analyze_audio_preview;

    #[test]
    fn each_plot_owns_its_pass_and_only_measurements_can_be_exported() {
        let (session, id) = missing_opus_frame();
        let (data, plan) =
            analyze_audio_preview(crate::playback().audio(), &session, id, 1, &false.into())
                .unwrap();
        let gap = data.pcm.gaps[0].clone();
        let mut plot = ContextPlot {
            image: render_image(spectrogram_image(&data, None)),
            heat_channel: None,
            requested_channel: None,
            heat_task: None,
            visible: 0..data.samples(),
            data: data.clone(),
            playout: plan.map(Concealment::new),
            selection: Some(gap.clone()),
            probe: None,
        };
        assert!(!plot.can_listen());
        let mode = plot.playout.as_mut().unwrap();
        let stale = mode.toggle().unwrap();
        assert!(mode.preparing());
        let delayed = mode.plan.prepare(&session, &stale);
        assert!(mode.toggle().is_none());
        assert!(stale.load(Ordering::Relaxed));
        let current = mode.toggle().unwrap();
        assert!(!mode.finish(&stale, &data, delayed));
        assert!(mode.preparing());
        assert!(mode.finish(&current, &data, Err(AudioContextError::PlayoutLimit(id))));
        assert!(mode.error().is_some());
        assert!(!plot.can_listen());
        let mode = plot.playout.as_mut().unwrap();
        let flag = mode.toggle().unwrap();
        let result = mode.plan.prepare(&session, &flag);
        assert!(mode.finish(&flag, &data, result));
        assert!(plot.can_listen());
        assert_eq!(plot.synthesized_samples(), gap.len());
        assert_eq!(plot.covered_samples(), 0);
        assert_eq!(plot.gap_selection(), Some(gap));
        assert!(plot.playout.as_mut().unwrap().toggle().is_none());
        assert!(!plot.can_listen());
        let pending = plot.playout.as_mut().unwrap().toggle().unwrap();
        drop(plot);
        assert!(pending.load(Ordering::Relaxed));
    }
}
