//! One bounded audio window for the active stage. Single-frame decoding and
//! context analysis never compete for the same stateful codec instance.
use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use analyzer_app::{AnalysisView, AudioScope, SessionId, StageDataKind};
use analyzer_core::{AnalysisSession, FrameId, SourceId, TrackId};
use analyzer_playback::{AudioContext, ChannelLayout, DecodeError};
use analyzer_runtime::context::{
    AudioContextError, PlayoutPlan, PreparedPlayout, analyze_audio_preview,
};
use gpui::{App, Context, Entity, FocusHandle, RenderImage, Task};
use yams_diagnostics::{Diagnostic, find_source, log_failure};

use super::{
    engine_store::{EngineStore, render_image},
    playback::{ListenChannel, MonitorMode, Playback, PlaybackError, PlaybackStatus},
};
use crate::views::audio::context::spectrogram_image;

mod playout;
use playout::Concealment;

#[derive(Debug)]
struct PlotData {
    data: Arc<AudioContext>,
    pixels: image::RgbaImage,
    plan: Option<PlayoutPlan>,
}

type PlotResult = Result<PlotData, AudioContextError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Target {
    tab: SessionId,
    source: SourceId,
    track: TrackId,
    program: Option<analyzer_playback::AudioProgram>,
    anchor: FrameId,
    seconds: u32,
}

impl Target {
    fn active(store: &EngineStore) -> Option<Self> {
        let tab = store.engine.try_active_tab()?;
        let StageDataKind::Audio { frame_id, .. } = tab.stage_data else {
            return None;
        };
        if tab.analysis_view != AnalysisView::Audio || store.engine.secondary_tab().is_some() {
            return None;
        }
        Some(Self {
            tab: tab.id,
            source: tab.session.source_id,
            track: tab.session.frame(frame_id)?.track_id,
            program: tab.decode_program,
            anchor: frame_id,
            seconds: tab.audio_focus.seconds,
        })
    }

    fn analyze(self, session: &AnalysisSession, cancel: &AtomicBool) -> PlotResult {
        let mut cursor = crate::playback().audio();
        cursor.select_program(self.program);
        let (data, plan) =
            analyze_audio_preview(cursor, session, self.anchor, self.seconds, cancel)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(AudioContextError::Cancelled);
        }
        let pixels = spectrogram_image(&data, None);
        Ok(PlotData { data, pixels, plan })
    }

    // The worker can finish after selection, refresh or tab closure. Report
    // only a decoder failure that actually reaches the active negative cache.
    fn accept(self, result: PlotResult, cancel: &AtomicBool) -> Option<PlotResult> {
        if cancel.load(Ordering::Relaxed) || matches!(result, Err(AudioContextError::Cancelled)) {
            return None;
        }
        if let Err(error) = &result
            && matches!(
                find_source::<DecodeError>(error),
                Some(DecodeError::DecoderFailed(_))
            )
        {
            log_failure!(
                WARN,
                "analyzer.audio_context",
                error,
                error.diagnostic_or("audio.context.decode"),
                "Could not decode the audio window",
                tab_id = self.tab.0,
                track_id = self.track.0,
                frame_id = self.anchor.0,
                seconds = self.seconds
            );
        }
        Some(result)
    }
}

struct Request {
    target: Target,
    // An append preserves the analyzed prefix. A repaired capture does not.
    revision: u64,
    cancel: Arc<AtomicBool>,
}

impl Request {
    fn finish_playback(
        &self,
        active: Target,
        output: Playback,
        samples: &Range<usize>,
    ) -> Option<Arc<PlaybackError>> {
        // Adjacent frames may reuse the same plot but supersede the audition.
        if active != self.target || self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let error = output.into_failure()?;
        log_failure!(
            WARN,
            "analyzer.audio_playback",
            error.as_ref(),
            error.diagnostic_or("audio.playback"),
            "Audio preview failed",
            tab_id = self.target.tab.0,
            track_id = self.target.track.0,
            frame_id = self.target.anchor.0,
            start_sample = samples.start,
            end_sample = samples.end
        );
        Some(error)
    }

    fn matches(
        &self,
        target: Target,
        session: &AnalysisSession,
        data: Option<&AudioContext>,
    ) -> bool {
        (self.revision == session.revision || session.extends_revision(self.revision))
            && Target {
                anchor: target.anchor,
                ..self.target
            } == target
            && (target.anchor == self.target.anchor
                || data.is_some_and(|d| d.span(target.anchor).is_some()))
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub(crate) struct ContextPlot {
    pub(crate) playout: Option<Concealment>,
    pub data: Arc<AudioContext>,
    pub image: Arc<RenderImage>,
    /// None pools the peak across channels. The rendered texture remains
    /// authoritative until the replacement for this exact window is ready.
    pub heat_channel: Option<usize>,
    pub requested_channel: Option<usize>,
    heat_task: Option<Task<()>>,
    pub visible: Range<usize>,
    pub selection: Option<Range<usize>>,
    /// Exact time and nearest frequency bin in this particular window.
    pub probe: Option<(usize, Option<usize>)>,
}

impl ContextPlot {
    pub(crate) fn range(&self) -> &Range<usize> {
        self.selection.as_ref().unwrap_or(&self.visible)
    }

    fn listening_samples(&self) -> Option<&Arc<PreparedPlayout>> {
        self.playout.as_ref()?.active()
    }

    pub(crate) fn synthesized_samples(&self) -> usize {
        self.listening_samples()
            .map_or(0, |data| data.synthesized_samples(self.range().clone()))
    }

    pub(crate) fn can_listen(&self) -> bool {
        !self.playout.as_ref().is_some_and(Concealment::preparing)
            && (self.covered_samples() > 0
                || self.synthesized_samples() > 0
                || self
                    .listening_samples()
                    .is_some_and(|data| data.has_replacement(self.range().clone())))
    }

    /// Only original measurements contribute to coverage and WAV export.
    pub(crate) fn covered_samples(&self) -> usize {
        let range = self.range();
        let spans = &self.data.spans;
        let from = spans.partition_point(|span| span.samples.end <= range.start);
        spans[from..]
            .iter()
            .take_while(|span| span.samples.start < range.end)
            .map(|span| {
                span.samples
                    .end
                    .min(range.end)
                    .saturating_sub(span.samples.start.max(range.start))
            })
            .sum()
    }

    pub(crate) fn gap_selection(&self) -> Option<Range<usize>> {
        let range = self.selection.as_ref()?;
        let spans = &self.data.spans;
        let first = spans.partition_point(|span| span.samples.end <= range.start);
        spans
            .get(first)
            .is_none_or(|span| span.samples.start >= range.end)
            .then(|| range.clone())
    }

    fn follow(&mut self, frame: FrameId) {
        if self.gap_selection().is_some() {
            self.selection = None;
        }
        if self
            .probe
            .is_some_and(|(sample, _)| self.data.frame_at(sample) != Some(frame))
        {
            self.probe = None;
        }
        let spans = self.data.frame_spans(frame);
        if !spans.is_empty()
            && spans
                .iter()
                .all(|s| s.samples.end <= self.visible.start || s.samples.start >= self.visible.end)
        {
            self.visible = 0..self.data.samples();
            self.selection = None;
        }
    }
}

/// Inspecting the source bytes releases the PCM, texture and player. Keep only
/// the frame-local coordinates, since Back can decode a differently centered window.
struct ReturnProbe {
    target: Target,
    revision: u64,
    sample: usize,
    bin: Option<usize>,
    bins: usize,
    sample_rate: u32,
    layout: ChannelLayout,
}

impl ReturnProbe {
    fn capture(request: &Request, plot: &ContextPlot) -> Option<Self> {
        let (at, bin) = plot.probe?;
        let (frame, sample) = plot.data.frame_sample(at)?;
        (frame == request.target.anchor).then(|| Self {
            target: request.target,
            revision: request.revision,
            sample,
            bin,
            bins: plot.data.bins,
            sample_rate: plot.data.pcm.sample_rate,
            layout: plot.data.pcm.layout.clone(),
        })
    }

    fn restore(
        &self,
        target: Target,
        session: &AnalysisSession,
        data: &AudioContext,
    ) -> Option<(usize, Option<usize>)> {
        if self.target != target
            || session.source_id != target.source
            || (self.revision != session.revision && !session.extends_revision(self.revision))
            || self.sample_rate != data.pcm.sample_rate
            || self.layout != data.pcm.layout
            || self
                .bin
                .is_some_and(|i| self.bins != data.bins || i >= data.bins)
        {
            return None;
        }
        let at = data.context_sample(target.anchor, self.sample)?;
        Some((at, self.bin))
    }
}

/// Dropping the preview stops both the output and the UI refresh task.
struct Preview {
    output: Playback,
    _poll: Task<()>,
}

/// Display options persist across frame steps. Only the active window owns a
/// texture, and data-dependent ranges are always discarded with its samples.
pub struct AudioContextStore {
    engine: Entity<EngineStore>,
    pub(crate) focus: FocusHandle,
    request: Option<Request>,
    return_probe: Option<ReturnProbe>,
    plot: Option<ContextPlot>,
    pub(crate) error: Option<AudioContextError>,
    pub(crate) appended: bool,
    preview: Option<Preview>,
    pub(crate) playback_error: Option<Arc<PlaybackError>>,
    pub(crate) repeat: bool,
    pub(crate) channel: Option<ListenChannel>,
}

impl AudioContextStore {
    /// Follow moves the selection on every capture publication. Let the user
    /// pin a snapshot before starting a longer transform or making a selection.
    pub(crate) fn needs_pin(&self, cx: &App) -> bool {
        let live = &self.engine.read(cx).active_tab().live;
        live.is_live && live.following && !live.paused
    }

    pub fn new(engine: Entity<EngineStore>, cx: &mut Context<Self>) -> Self {
        cx.observe(&engine, |this, _, cx| this.sync(cx)).detach();
        cx.on_release(|this, cx| this.clear(cx)).detach();
        Self {
            engine,
            focus: cx.focus_handle(),
            request: None,
            return_probe: None,
            plot: None,
            error: None,
            appended: false,
            preview: None,
            playback_error: None,
            repeat: false,
            channel: None,
        }
    }

    fn clear(&mut self, cx: &mut App) {
        self.stop_preview();
        self.request = None;
        if let Some(plot) = self.plot.take() {
            cx.drop_image(plot.image, None);
        }
        self.appended = false;
        self.error = None;
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.clear(cx);
        self.sync(cx);
        cx.notify();
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let engine = self.engine.read(cx);
        let target = Target::active(engine).filter(|_| !self.needs_pin(cx));
        let Some(target) = target else {
            if let Some(request) = &self.request {
                self.return_probe = self
                    .plot
                    .as_ref()
                    .and_then(|p| ReturnProbe::capture(request, p));
            }
            if !engine.engine.try_active_tab().is_some_and(|tab| {
                tab.analysis_view == AnalysisView::Bitstream
                    && tab.audio_focus.scope == AudioScope::Context
                    && self
                        .return_probe
                        .as_ref()
                        .is_some_and(|p| p.target.tab == tab.id)
            }) {
                self.return_probe = None;
            }
            if self.request.is_some() {
                self.clear(cx);
                cx.notify();
            }
            return;
        };
        let return_probe = self.return_probe.take();
        // A short visit to Frame keeps the same decoded window and range.
        // Never keep an output stream alive when the player is hidden.
        if engine.active_tab().audio_focus.scope != AudioScope::Context {
            self.stop_preview();
            if let Some(mode) = self.plot.as_mut().and_then(|plot| plot.playout.as_mut()) {
                mode.cancel_pending();
            }
            if self.request.as_ref().is_some_and(|request| {
                !request.matches(
                    target,
                    &engine.active_tab().session,
                    self.plot.as_ref().map(|p| p.data.as_ref()),
                )
            }) {
                self.clear(cx);
            }
            return;
        }
        let session = engine.active_tab().session.clone();
        if let Some(request) = &mut self.request
            && request.matches(
                target,
                &session,
                self.plot.as_ref().map(|p| p.data.as_ref()),
            )
        {
            // Keep the time axis stable during inspection, including while live
            // data arrives. A new selection outside this window starts a new job.
            self.appended |= request.revision != session.revision;
            request.revision = session.revision;
            if target.anchor != request.target.anchor
                && let Some(plot) = &mut self.plot
            {
                plot.follow(target.anchor);
                request.target.anchor = target.anchor;
                self.stop_preview();
                cx.notify();
            }
            return;
        }

        self.clear(cx);
        let cancel = Arc::new(AtomicBool::new(false));
        self.request = Some(Request {
            target,
            revision: session.revision,
            cancel: cancel.clone(),
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let flag = cancel.clone();
            let (result, probe) = cx
                .background_executor()
                .spawn(async move {
                    let result = target.analyze(&session, &flag);
                    let probe = result.as_ref().ok().and_then(|plot| {
                        return_probe.and_then(|p| p.restore(target, &session, &plot.data))
                    });
                    (result, probe)
                })
                .await;
            // A dropped entity also owns no cache or image to update.
            let _ = this.update(cx, |store, cx| {
                let Some(result) = target.accept(result, &cancel) else {
                    return;
                };
                match result {
                    Ok(PlotData { data, pixels, plan }) => {
                        // A new window can have a different channel order. Never
                        // carry a numeric solo across a layout or track change.
                        store.channel = MonitorMode::for_layout(&data.pcm.layout)
                            .can_mix()
                            .then_some(ListenChannel::Mix);
                        store.plot = Some(ContextPlot {
                            visible: 0..data.samples(),
                            data,
                            playout: plan.map(Concealment::new),
                            image: render_image(pixels),
                            heat_channel: None,
                            requested_channel: None,
                            heat_task: None,
                            selection: None,
                            probe,
                        });
                    }
                    Err(error) => store.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn select(&mut self, range: Option<Range<usize>>, cx: &mut Context<Self>) {
        self.stop_preview();
        if let Some(plot) = &mut self.plot {
            plot.probe = None;
            plot.selection = range.filter(|r| {
                !r.is_empty() && plot.visible.start <= r.start && r.end <= plot.visible.end
            });
            cx.notify();
        }
    }

    /// Switching the displayed plane never restarts playback, transforms PCM,
    /// or changes the sample selection. Keep a single texture and pending job.
    pub(crate) fn show_spectrum(&mut self, channel: Option<usize>, cx: &mut Context<Self>) {
        let Some(plot) = &mut self.plot else { return };
        if channel.is_some_and(|i| i >= plot.data.channels.len())
            || channel == plot.requested_channel
        {
            return;
        }
        plot.heat_task = None;
        plot.requested_channel = channel;
        cx.notify();
        if channel == plot.heat_channel {
            return;
        }
        let data = plot.data.clone();
        plot.heat_task = Some(cx.spawn(async move |this, cx| {
            let source = data.clone();
            let pixels = cx
                .background_executor()
                .spawn(async move { spectrogram_image(&source, channel) })
                .await;
            // Closing the tab owns cancellation and may drop the entity.
            let _ = this.update(cx, |store, cx| {
                let Some(current) = &mut store.plot else {
                    return;
                };
                if !Arc::ptr_eq(&data, &current.data) || channel != current.requested_channel {
                    return;
                }
                let old = std::mem::replace(&mut current.image, render_image(pixels));
                cx.drop_image(old, None);
                current.heat_channel = channel;
                cx.notify();
            });
        }));
    }

    pub(crate) fn measure(&mut self, sample: usize, bin: Option<usize>, cx: &mut Context<Self>) {
        if let Some(plot) = &mut self.plot
            && plot.visible.contains(&sample)
            && plot.data.frame_at(sample).is_some()
            && bin.is_none_or(|i| i < plot.data.bins)
        {
            plot.probe = Some((sample, bin));
            cx.notify();
        }
    }

    pub(crate) fn zoom(&mut self, reset: bool, cx: &mut Context<Self>) {
        self.stop_preview();
        if let Some(plot) = &mut self.plot {
            let selection = plot.selection.take();
            plot.probe = None;
            plot.visible = if reset {
                0..plot.data.samples()
            } else {
                selection.unwrap_or_else(|| plot.visible.clone())
            };
            cx.notify();
        }
    }

    pub(crate) fn playback_status(&self) -> Option<PlaybackStatus> {
        self.preview.as_ref().map(|preview| preview.output.status())
    }

    pub(crate) fn playhead(&self) -> Option<usize> {
        match self.playback_status()? {
            PlaybackStatus::Playing(sample) | PlaybackStatus::Paused(sample) => Some(sample),
            _ => None,
        }
    }

    fn finish_preview(&mut self, cx: &App) {
        if let Some(preview) = self.preview.take()
            && let Some(request) = &self.request
            && let Some((active, plot)) = self.active_plot(cx)
        {
            self.playback_error = request.finish_playback(active, preview.output, plot.range());
        }
    }

    fn stop_preview(&mut self) {
        self.preview = None;
        self.playback_error = None;
    }

    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        self.stop_preview();
        cx.notify();
    }

    pub(crate) fn toggle_repeat(&mut self, cx: &mut Context<Self>) {
        self.repeat = !self.repeat;
        if let Some(preview) = &self.preview {
            preview.output.set_repeat(self.repeat);
        }
        cx.notify();
    }

    pub(crate) fn listen(&mut self, channel: ListenChannel, cx: &mut Context<Self>) {
        if !self
            .plot
            .as_ref()
            .is_some_and(|plot| channel.valid(&plot.data.pcm.layout))
        {
            return;
        }
        if let Some(preview) = &self.preview
            && !preview.output.set_channel(channel)
        {
            return;
        }
        self.channel = Some(channel);
        cx.notify();
    }

    pub(crate) fn toggle_playback(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(plot) = self.visible_plot(cx).filter(|plot| plot.can_listen()) else {
            return false;
        };
        let Some(channel) = self.channel.filter(|c| c.valid(&plot.data.pcm.layout)) else {
            return false;
        };
        if let Some(preview) = &self.preview {
            match preview.output.status() {
                PlaybackStatus::Opening => return false,
                status @ (PlaybackStatus::Playing(_) | PlaybackStatus::Paused(_)) => {
                    preview
                        .output
                        .set_paused(matches!(status, PlaybackStatus::Playing(_)));
                    cx.notify();
                    return true;
                }
                PlaybackStatus::Ended | PlaybackStatus::Failed => {}
            }
        }
        let data = plot.data.clone();
        let playout = plot.listening_samples().cloned();
        let samples = plot.range().clone();
        // A retry can arrive before the next 33 ms poll. Retire that attempt
        // here so a completed failure is still observed exactly once.
        self.finish_preview(cx);
        let output = Playback::start(data, playout, samples, channel, self.repeat);
        self.playback_error = None;
        // Read the output cursor. The UI clock never advances the PCM position
        // or changes the frame being inspected.
        let poll = cx.spawn(async move |this, cx| {
            let mut paused = false;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                let Ok(true) = this.update(cx, |store, cx| {
                    let Some(status) = store.playback_status() else {
                        return false;
                    };
                    match status {
                        PlaybackStatus::Opening => return true,
                        PlaybackStatus::Playing(_) => paused = false,
                        PlaybackStatus::Paused(_) if paused => return true,
                        PlaybackStatus::Paused(_) => paused = true,
                        PlaybackStatus::Ended | PlaybackStatus::Failed => store.finish_preview(cx),
                    }
                    cx.notify();
                    store.preview.is_some()
                }) else {
                    break;
                };
            }
        });
        self.preview = Some(Preview {
            output,
            _poll: poll,
        });
        cx.notify();
        true
    }

    pub(crate) fn playback_time_us(&self, cx: &App) -> Option<i64> {
        let sample = self.playhead()?;
        let plot = self.visible_plot(cx)?;
        let us = (sample as i128)
            .saturating_mul(1_000_000)
            .checked_div(i128::from(plot.data.pcm.sample_rate))?;
        Some(plot.data.start_us.saturating_add(i64::try_from(us).ok()?))
    }

    /// Rendering and delayed input callbacks must follow the same source,
    /// selection, and revision checks as playback and WAV export.
    pub(crate) fn visible_plot(&self, cx: &App) -> Option<&ContextPlot> {
        self.active_plot(cx).map(|(_, plot)| plot)
    }

    pub(crate) fn owns_window(&self, owner: &std::sync::Weak<AudioContext>, cx: &App) -> bool {
        self.visible_plot(cx)
            .is_some_and(|plot| owner.ptr_eq(&Arc::downgrade(&plot.data)))
    }

    fn active_plot(&self, cx: &App) -> Option<(Target, &ContextPlot)> {
        let plot = self.plot.as_ref()?;
        let engine = self.engine.read(cx);
        let target = Target::active(engine)?;
        (engine.active_tab().audio_focus.scope == AudioScope::Context
            && !self.needs_pin(cx)
            && self.request.as_ref()?.matches(
                target,
                &engine.active_tab().session,
                Some(&plot.data),
            ))
        .then_some((target, plot))
    }

    pub(crate) fn save_wave(&self, cx: &mut Context<Self>) {
        let Some(plot) = self
            .visible_plot(cx)
            .filter(|plot| plot.covered_samples() > 0)
        else {
            return;
        };
        self.engine.update(cx, |store, cx| {
            store.export_audio(plot.data.clone(), plot.range().clone(), cx);
        });
    }
}

#[cfg(test)]
pub(super) fn missing_opus_frame() -> (AnalysisSession, FrameId) {
    let bytes = include_bytes!("../../../decode/src/test_opus.flv");
    let mut session =
        analyzer_inputs::Inputs::from_bytes("listen.flv", bytes.as_slice().into(), None).unwrap();
    // Preserve the packet's stereo 20 ms TOC, with a zero-byte coded frame.
    let frame = &mut session.frames[3];
    frame.payload_range.end = frame.payload_range.start + 1;
    let id = frame.id;
    (session, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::demo::DEMO_AAC_ADTS;
    use analyzer_runtime::context::analyze_audio_context;

    fn capture_logs() -> (yams_diagnostics::testing::LogBuffer, impl Drop) {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(logs.writer())
            .finish();
        (logs, yams_diagnostics::testing::set_default!(subscriber))
    }

    #[test]
    fn a_failed_audition_is_reported_once_by_its_active_window() {
        let session =
            analyzer_inputs::Inputs::from_bytes("PRIVATE.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let request = Request {
            target: Target {
                tab: SessionId(19),
                source: session.source_id,
                track: session.frames[0].track_id,
                program: None,
                anchor: FrameId(3),
                seconds: 1,
            },
            revision: session.revision,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let data = Arc::new(
            analyze_audio_context(
                crate::playback().audio(),
                &session,
                FrameId(3),
                1,
                &false.into(),
            )
            .unwrap(),
        );
        let (logs, _guard) = capture_logs();
        let samples = 17..17;
        // An empty range fails synchronously before the device worker starts.
        let attempt = || {
            Playback::start(
                data.clone(),
                None,
                samples.clone(),
                ListenChannel::Mix,
                false,
            )
        };
        let output = attempt();
        for _ in 0..3 {
            assert_eq!(output.status(), PlaybackStatus::Failed);
        }
        let adjacent = Target {
            anchor: FrameId(2),
            ..request.target
        };
        assert!(
            request
                .finish_playback(adjacent, attempt(), &samples)
                .is_none()
        );
        assert!(logs.contents().is_empty());
        let error = request
            .finish_playback(request.target, output, &samples)
            .unwrap();
        assert!(matches!(error.as_ref(), PlaybackError::InvalidRange { .. }));
        request.cancel.store(true, Ordering::Relaxed);
        assert!(
            request
                .finish_playback(request.target, attempt(), &samples)
                .is_none()
        );
        let text = logs.contents();
        assert_eq!(text.lines().count(), 1, "{text}");
        for field in [
            "analyzer.audio_playback",
            "audio.playback.range",
            "tab_id=19",
            "frame_id=3",
            "start_sample=17",
            "end_sample=17",
        ] {
            assert!(text.contains(field), "{text}");
        }
        assert!(!text.contains("PRIVATE"));
        assert_eq!(Arc::strong_count(&data), 1);
    }

    #[test]
    fn failed_plot_keeps_the_decoder_cause_and_reports_only_the_active_job() {
        let (logs, _guard) = capture_logs();
        let mut session =
            analyzer_inputs::Inputs::from_bytes("PRIVATE.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let target = Target {
            tab: SessionId(19),
            source: session.source_id,
            track: session.frames[0].track_id,
            program: None,
            anchor: FrameId(3),
            seconds: 1,
        };
        let cancel = AtomicBool::new(false);
        let cancelled = target.analyze(&session, &true.into());
        assert!(matches!(cancelled, Err(AudioContextError::Cancelled)));
        assert!(target.accept(cancelled, &cancel).is_none());
        assert!(matches!(
            target.accept(Err(AudioContextError::NoSamples(target.anchor)), &cancel),
            Some(Err(AudioContextError::NoSamples(_)))
        ));
        for frame in &mut session.frames {
            if frame.id == target.anchor {
                frame.byte_range.end = frame.byte_range.start + 1;
            } else {
                frame.is_corrupted = true;
            }
        }
        let stale = target.analyze(&session, &cancel);
        assert!(target.accept(stale, &true.into()).is_none());
        let failed = target.analyze(&session, &cancel);
        let error = target.accept(failed, &cancel).unwrap().unwrap_err();
        assert!(matches!(
            find_source::<DecodeError>(&error),
            Some(DecodeError::DecoderFailed(_))
        ));
        assert!(matches!(
            find_source::<wire_codec::WireCodecError>(&error),
            Some(wire_codec::WireCodecError::UnexpectedEof { .. })
        ));
        assert!(error.to_string().contains("Frame #3"));
        let request = Request {
            target,
            revision: session.revision,
            cancel: Arc::new(cancel),
        };
        assert!(request.matches(target, &session, None));
        assert!(!request.matches(
            Target {
                anchor: FrameId(4),
                ..target
            },
            &session,
            None
        ));
        session.frames[3].codec = analyzer_core::CodecKind::Unknown("PRIVATE_CODEC".into());
        let unsupported = target.analyze(&session, &request.cancel);
        let unsupported = target
            .accept(unsupported, &request.cancel)
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            unsupported,
            AudioContextError::UnsupportedCodec(_)
        ));
        let text = logs.contents();
        assert_eq!(text.lines().count(), 1, "{text}");
        for field in [
            "analyzer.audio_context",
            "wire.unexpected_eof",
            "tab_id=19",
            "selected=3",
            "skipped=8",
        ] {
            assert!(text.contains(field), "{text}");
        }
        assert!(!format!("{error} {unsupported} {text}").contains("PRIVATE"));
    }

    #[test]
    fn preview_and_export_prefer_the_selection_and_reject_gap_only_ranges() {
        let session =
            analyzer_inputs::Inputs::from_bytes("audio.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let mut data = analyze_audio_context(
            crate::playback().audio(),
            &session,
            FrameId(0),
            1,
            &AtomicBool::new(false),
        )
        .unwrap();
        let gap = data.spans.remove(1).samples;
        let mut plot = ContextPlot {
            image: render_image(spectrogram_image(&data, None)),
            heat_channel: None,
            requested_channel: None,
            heat_task: None,
            data: Arc::new(data),
            playout: None,
            visible: gap.start - 20..gap.end + 10,
            selection: None,
            probe: None,
        };
        assert_eq!(plot.range(), &plot.visible);
        assert_eq!(plot.covered_samples(), 30);
        plot.selection = Some(gap.clone());
        assert_eq!(plot.range(), &gap);
        assert_eq!(plot.covered_samples(), 0);
        assert_eq!(plot.gap_selection(), Some(gap.clone()));
        plot.selection = Some(gap.end - 1..gap.end + 1);
        assert_eq!(plot.covered_samples(), 1);
        assert_eq!(plot.gap_selection(), None);
        plot.follow(FrameId(0));
        assert!(plot.selection.is_some());
        plot.follow(FrameId(3));
        assert_eq!(*plot.range(), 0..plot.data.samples());
        assert!(plot.selection.is_none());
    }

    #[test]
    fn returning_from_bytes_remaps_the_probe_without_retaining_pcm_or_crossing_epochs() {
        let mut session =
            analyzer_inputs::Inputs::from_bytes("audio.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let target = Target {
            tab: SessionId(1),
            source: session.source_id,
            track: session.frames[0].track_id,
            program: None,
            anchor: FrameId(0),
            seconds: 1,
        };
        let request = Request {
            target,
            revision: session.revision,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let mut data = analyze_audio_context(
            crate::playback().audio(),
            &session,
            target.anchor,
            target.seconds,
            &request.cancel,
        )
        .unwrap();
        let mut plot = ContextPlot {
            image: render_image(spectrogram_image(&data, None)),
            heat_channel: None,
            requested_channel: None,
            heat_task: None,
            visible: 0..data.samples(),
            data: Arc::new(data.clone()),
            playout: None,
            selection: None,
            probe: Some((data.spans[0].samples.start + 500, Some(20))),
        };
        let pcm = Arc::downgrade(&plot.data);
        let mark = ReturnProbe::capture(&request, &plot).unwrap();
        plot.probe = Some((data.spans[1].samples.start, None));
        assert!(ReturnProbe::capture(&request, &plot).is_none());
        drop(plot);
        assert!(pcm.upgrade().is_none());

        data.spans[0].samples = 100..940;
        data.spans[0].first_sample = 150;
        assert_eq!(mark.restore(target, &session, &data), Some((450, Some(20))));
        assert_eq!(data.frame_sample(450), Some((target.anchor, 500)));
        for other in [
            Target {
                tab: SessionId(2),
                ..target
            },
            Target {
                source: SourceId::allocate(),
                ..target
            },
            Target {
                track: TrackId(99),
                ..target
            },
            Target {
                seconds: 5,
                ..target
            },
            Target {
                anchor: FrameId(1),
                ..target
            },
        ] {
            assert!(mark.restore(other, &session, &data).is_none());
        }
        data.spans[0].first_sample = 501;
        assert!(mark.restore(target, &session, &data).is_none());
        data.spans[0].first_sample = 150;
        data.bins += 1;
        assert!(mark.restore(target, &session, &data).is_none());
        data.bins -= 1;
        let layout = data.pcm.layout.clone();
        data.pcm.layout = ChannelLayout::discrete(layout.len() as u16);
        assert!(mark.restore(target, &session, &data).is_none());
        data.pcm.layout = layout;
        session.revision += 1;
        assert!(mark.restore(target, &session, &data).is_none());
    }

    #[test]
    fn cache_follows_only_frames_in_the_same_window_and_drops_cancel_work() {
        let mut session =
            analyzer_inputs::Inputs::from_bytes("audio.aac", DEMO_AAC_ADTS.repeat(8).into(), None)
                .unwrap();
        let target = Target {
            tab: SessionId(1),
            source: session.source_id,
            track: session.frames[0].track_id,
            program: None,
            anchor: FrameId(0),
            seconds: 1,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let request = Request {
            target,
            revision: session.revision,
            cancel: cancelled.clone(),
        };
        let other = Target {
            anchor: FrameId(8),
            ..target
        };
        assert!(request.matches(target, &session, None));
        assert!(!request.matches(other, &session, None));
        let data = analyze_audio_context(
            crate::playback().audio(),
            &session,
            target.anchor,
            1,
            &cancelled,
        )
        .unwrap();
        assert!(request.matches(other, &session, Some(&data)));
        for changed in [
            Target {
                tab: SessionId(2),
                ..target
            },
            Target {
                track: TrackId(2),
                ..target
            },
            Target {
                program: Some(analyzer_playback::AudioProgram::Independent(1)),
                ..target
            },
            Target {
                anchor: FrameId(62),
                ..target
            },
            Target {
                seconds: 30,
                ..target
            },
        ] {
            assert!(!request.matches(changed, &session, Some(&data)));
        }
        session.revision += 1;
        assert!(!request.matches(target, &session, Some(&data)));
        drop(request);
        assert!(cancelled.load(Ordering::Relaxed));
    }
}
