//! One decoded access unit. The worker owns decoding, FFTs and codec probes.
//! Sample, FFT and source bit positions use their original, separate axes.
use std::ops::Range;

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Paragraph, Wrap},
};

use analyzer_app::{AppCommand, AudioPlot, SessionState, StageDataKind};
use analyzer_core::{EntityAnchor, SourceId, TrackKind};
use analyzer_playback::{
    AudioAnalysis, AudioOrigin, AudioRegion, AudioSampleCode, AudioSynthesis, AudioWindow,
    AudioWindowKind, ChannelAnalysis, DecodeError, frame::measured_ranges,
};
use analyzer_runtime::{
    context::bin_samples,
    decode::{AnalyzedAudio, DecodeKey, DecodeMode},
};

use crate::ui::{ACCENT, DIM, SELECTED, WARNING, clean, panel, wrap_lines};

#[cfg(test)]
mod tests;

// A decoded record can be arbitrarily long. Move its window instead of
// reducing an entire PCM plane on every terminal repaint.
const MAX_WINDOW: usize = 16_384;
const MAX_REGIONS: usize = 16;
const MAX_ORIGINS: usize = 128;
const MAX_FIELDS: usize = 12;
const MAX_SERIES: usize = 4;

// A tiny measured signal must not read as digital silence.
fn pcm_level(value: impl Into<f64>) -> String {
    let value = value.into();
    if value != 0. && value.abs() < 0.000001 {
        format!("{value:+.5e}")
    } else {
        format!("{value:+.7}")
    }
}

fn window_labels(kind: AudioWindowKind) -> (&'static str, &'static str) {
    match kind {
        AudioWindowKind::OverlapAdd => ("Current block", "Synthesis history"),
        AudioWindowKind::TimeScaling => ("Original PCM", "Delayed PCM"),
    }
}

fn label(text: &str) -> String {
    const LIMIT: usize = 192;
    if text.len() <= LIMIT {
        clean(text)
    } else {
        format!("{}…", clean(&text[..text.floor_char_boundary(LIMIT)]))
    }
}

#[derive(Default)]
pub(crate) struct Audio {
    owner: Option<(SourceId, DecodeKey)>,
    zoom: u32,
    last_cursor: Option<(usize, Option<usize>)>,
    origin: usize,
    top: usize,
    page: usize,
}

struct View<'a> {
    audio: &'a AudioAnalysis,
    channel: usize,
    sample: Option<usize>,
    bin: Option<usize>,
    plot: AudioPlot,
    visible: Range<usize>,
}

impl View<'_> {
    fn plane(&self) -> &ChannelAnalysis {
        &self.audio.channels[self.channel]
    }

    fn cursor(&self) -> Option<usize> {
        match self.plot {
            AudioPlot::Waveform => self.sample,
            AudioPlot::Spectrum => self.bin,
        }
    }

    fn count(&self) -> usize {
        match self.plot {
            AudioPlot::Waveform => self.audio.samples_per_channel,
            AudioPlot::Spectrum => self.plane().spectrum.magnitudes.len(),
        }
    }

    fn speaker(&self) -> String {
        format!(
            "ch {} · {}",
            self.channel,
            self.audio.layout.label(self.channel)
        )
    }

    fn pcm(&self) -> String {
        let Some(i) = self.sample else {
            return "PCM · ← → pin a sample".into();
        };
        if let Some(sample) = self.audio.integer_sample(self.channel, i) {
            return format!(
                "PCM[{i}] {} · {} bit · native #{}",
                sample.value, sample.bits_per_sample, sample.native_index
            );
        }
        match self.audio.sample(self.channel, i) {
            Some(value) => format!("PCM[{i}] {}", pcm_level(value)),
            None => format!("PCM[{i}] — gap"),
        }
    }

    fn spectrum(&self) -> String {
        let fft = &self.plane().spectrum;
        if fft.magnitudes.is_empty() {
            return "No continuous run for FFT".into();
        }
        match self.bin {
            Some(i) => format!(
                "Bin {i} · {:.2} Hz · {:.6} FS",
                i as f64 * f64::from(fft.bin_hz),
                fft.magnitudes[i]
            ),
            None => fft.peak_hz.map_or_else(
                || "No dominant AC tone".into(),
                |hz| format!("Peak {hz:.2} Hz"),
            ),
        }
    }
}

fn program_suffix(tab: &SessionState) -> String {
    let StageDataKind::Audio { ref params, .. } = tab.stage_data else {
        return String::new();
    };
    let mut choices = params.program_choices();
    let first = choices.next();
    if tab.decode_program.is_none() && choices.next().is_none() {
        return String::new();
    }
    match tab.decode_program.or(first) {
        Some(analyzer_playback::AudioProgram::Independent(id)) => format!(" · P{id} · p next"),
        Some(analyzer_playback::AudioProgram::Complete(id)) => {
            format!(" · P{id} + dependents · p next")
        }
        None => String::new(),
    }
}

enum Unavailable<'a> {
    Status(&'static str),
    Failed(&'a DecodeError),
}

impl Unavailable<'_> {
    fn message(&self) -> &'static str {
        match self {
            Self::Status(text) => text,
            Self::Failed(DecodeError::Cancelled) => "Audio decode cancelled",
            Self::Failed(DecodeError::FrameNotFound(_)) => "Audio record not found",
            Self::Failed(DecodeError::UnsupportedTrack(_)) => "Audio decoder unavailable",
            Self::Failed(DecodeError::DecoderFailed(_)) => "Audio decode failed",
        }
    }

    fn render(&self, frame: &mut Frame<'_>, area: Rect, tab: &SessionState, focused: bool) {
        let inner = panel(
            frame,
            area,
            &format!("Audio{}", program_suffix(tab)),
            focused,
        );
        let mut rows = vec![Line::styled(self.message(), WARNING)];
        if let StageDataKind::Audio {
            frame_id, params, ..
        } = &tab.stage_data
        {
            rows.push(format!("Record #{} · {}", frame_id.0, label(&params.codec)).into());
        }
        if let Self::Failed(DecodeError::UnsupportedTrack(err) | DecodeError::DecoderFailed(err)) =
            self
        {
            rows.push(format!("#{} · {}", err.frame_id().0, label(err.summary())).into());
        }
        frame.render_widget(Paragraph::new(rows).wrap(Wrap { trim: true }), inner);
    }
}

impl Audio {
    pub(crate) fn cursor(
        &mut self,
        tab: &SessionState,
        result: Option<&AnalyzedAudio>,
    ) -> Option<crate::AudioCursor> {
        let view = self.view(tab, result).ok()?;
        if view.plot == AudioPlot::Spectrum && view.plane().spectrum.magnitudes.is_empty() {
            return None;
        }
        Some(crate::AudioCursor {
            channel: view.channel,
            sample: view.sample,
            bin: view.bin,
        })
    }
    /// Never pair a previous completion with a new record, even across a
    /// re-open with matching dense record IDs.
    fn view<'a>(
        &mut self,
        tab: &SessionState,
        result: Option<&'a AnalyzedAudio>,
    ) -> Result<View<'a>, Unavailable<'a>> {
        let StageDataKind::Audio { frame_id, .. } = tab.stage_data else {
            return Err(Unavailable::Status(
                if matches!(tab.selection.anchor, EntityAnchor::TrackTime { .. }) {
                    "Gap in the audio timeline · no PCM"
                } else if tab
                    .session
                    .tracks
                    .iter()
                    .any(|track| track.kind == TrackKind::Audio)
                {
                    "Select an audio record"
                } else {
                    "No audio track"
                },
            ));
        };
        let key = DecodeKey {
            session_id: tab.id,
            decode_gen: tab.decode_gen,
            frame_id,
            action: tab.decode_action,
            mode: DecodeMode::Audio(tab.decode_program),
        };
        let owner = (tab.session.source_id, key);
        if self.owner != Some(owner) {
            self.owner = Some(owner);
            self.reset_detail();
        }
        let result = result
            .filter(|r| r.key == key)
            .ok_or(Unavailable::Status("Waiting for audio decode…"))?;
        let audio = result.analysis.as_ref().map_err(Unavailable::Failed)?;
        if audio.samples_per_channel == 0 || audio.channels.is_empty() {
            return Err(Unavailable::Status("No decoded samples"));
        }
        if audio.layout.len() != audio.channels.len() {
            return Err(Unavailable::Status("Channel layout unavailable"));
        }
        // A mark on a stereo frame can outlive a switch to a mono frame.
        let channel = if tab.audio_focus.channel < audio.channels.len() {
            tab.audio_focus.channel
        } else {
            0
        };
        let plane = &audio.channels[channel];
        if plane.samples.len() != audio.samples_per_channel {
            return Err(Unavailable::Status("Incomplete audio channel"));
        }
        let sample = tab.audio_focus.frame_sample(audio.samples_per_channel);
        if self.last_cursor != Some((channel, sample)) {
            self.last_cursor = Some((channel, sample));
            self.reset_detail();
        }
        let mut view = View {
            audio,
            channel,
            sample,
            bin: tab
                .audio_focus
                .bin
                .filter(|&i| i < plane.spectrum.magnitudes.len()),
            plot: tab.audio_focus.plot,
            visible: 0..0,
        };
        let count = view.count();
        let width = (count.min(MAX_WINDOW) >> self.zoom).max(1).min(count);
        let start = view
            .cursor()
            .unwrap_or(0)
            .saturating_sub(width / 2)
            .min(count - width);
        view.visible = start..start + width;
        Ok(view)
    }

    fn reset_detail(&mut self) {
        self.origin = 0;
        self.top = 0;
    }

    pub(crate) fn locate(
        &mut self,
        tab: &SessionState,
        audio: Option<&AnalyzedAudio>,
        sample: usize,
        channel: Option<usize>,
    ) -> Result<AppCommand, &'static str> {
        let view = self.view(tab, audio).map_err(|e| e.message())?;
        let channel = channel.unwrap_or(view.channel);
        if channel >= view.audio.channels.len() {
            return Err("Channel index out of range");
        }
        if sample >= view.audio.samples_per_channel {
            return Err("Sample index out of range");
        }
        self.reset_detail();
        Ok(AppCommand::SetAudioCursor {
            channel,
            sample: Some(sample),
        })
    }

    pub(crate) fn key(
        &mut self,
        key: KeyCode,
        tab: &SessionState,
        audio: Option<&AnalyzedAudio>,
        detail: bool,
    ) -> Option<AppCommand> {
        use KeyCode::*;
        // Allow a return to the primary service even when the selected
        // programme is missing and there is no decoded plot.
        if key == Char('p')
            && let StageDataKind::Audio { ref params, .. } = tab.stage_data
        {
            let mut choices = params.program_choices();
            let current = tab
                .decode_program
                .or_else(|| params.program_choices().next());
            let next = choices
                .find(|p| Some(*p) == current)
                .and_then(|_| choices.next());
            if next.is_some() || tab.decode_program.is_some() {
                self.zoom = 0;
                self.reset_detail();
                return Some(AppCommand::SetAudioProgram(next));
            }
            return None;
        }
        if key == Char('w') {
            self.zoom = 0;
            self.top = 0;
            return Some(AppCommand::SetAudioPlot(match tab.audio_focus.plot {
                AudioPlot::Waveform => AudioPlot::Spectrum,
                AudioPlot::Spectrum => AudioPlot::Waveform,
            }));
        }
        let Ok(view) = self.view(tab, audio) else {
            return None;
        };
        if key == Enter || (detail && matches!(key, Left | Right)) {
            let evidence = Evidence::new(&view);
            let len = evidence.origins.len();
            if len == 0 {
                return None;
            }
            if key == Enter {
                let source = evidence.origins.get(self.origin)?;
                return Some(AppCommand::RevealAudioSource(source.origin.clone()));
            }
            self.origin = if key == Left {
                (self.origin + len - 1) % len
            } else {
                (self.origin + 1) % len
            };
            self.top = 0;
            return None;
        }
        if detail {
            self.top = match key {
                Home => 0,
                End => usize::MAX,
                Up => self.top.saturating_sub(1),
                Down => self.top.saturating_add(1),
                PageUp => self.top.saturating_sub(self.page.max(1)),
                PageDown => self.top.saturating_add(self.page.max(1)),
                _ => self.top,
            };
            return None;
        }
        match key {
            Up | Down => {
                let channels = view.audio.channels.len();
                let step = if key == Down { 1 } else { channels - 1 };
                return Some(AppCommand::SetAudioCursor {
                    channel: (view.channel + step) % channels,
                    sample: tab.audio_focus.sample,
                });
            }
            Char('+' | '=') if view.visible.len() > 1 => {
                self.zoom += 1;
                return None;
            }
            Char('-') => {
                self.zoom = self.zoom.saturating_sub(1);
                return None;
            }
            _ => {}
        }
        let last = view.count().checked_sub(1)?;
        let step = if matches!(key, PageUp | PageDown) {
            view.visible.len()
        } else {
            1
        };
        let index = match key {
            Home => 0,
            End => last,
            Left | PageUp => view.cursor().map_or(last, |i| i.saturating_sub(step)),
            Right | PageDown => view
                .cursor()
                .map_or(0, |i| i.saturating_add(step).min(last)),
            _ => return None,
        };
        Some(match view.plot {
            AudioPlot::Waveform => AppCommand::SetAudioSample(Some(index)),
            AudioPlot::Spectrum => AppCommand::SetSpectrumBin(Some(index)),
        })
    }

    pub(crate) fn render_main(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        audio: Option<&AnalyzedAudio>,
        focused: bool,
    ) {
        let view = match self.view(tab, audio) {
            Ok(view) => view,
            Err(error) => return error.render(frame, area, tab, focused),
        };
        let (name, units, readout) = match view.plot {
            AudioPlot::Waveform => ("Waveform", "samples · ±1 FS", view.pcm()),
            AudioPlot::Spectrum => ("Spectrum", "bins · −96…0 dBFS", view.spectrum()),
        };
        let title = format!(
            "{name} · {} · {} Hz{}",
            view.speaker(),
            view.audio.sample_rate,
            program_suffix(tab)
        );
        let inner = panel(frame, area, &title, focused);
        if inner.is_empty() {
            return;
        }
        frame.render_widget(Line::styled(readout, ACCENT), inner);
        if inner.height < 2 || view.visible.is_empty() {
            return;
        }
        let range = format!(
            "{}..{} / {} {units}",
            view.visible.start,
            view.visible.end,
            view.count()
        );
        frame.render_widget(
            Line::styled(range, DIM),
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        );
        let graph = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 2);
        render_plot(frame, graph, &view);
    }

    pub(crate) fn render_detail(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        audio: Option<&AnalyzedAudio>,
        focused: bool,
    ) {
        let view = match self.view(tab, audio) {
            Ok(view) => view,
            Err(error) => return error.render(frame, area, tab, focused),
        };
        let inner = panel(frame, area, "Audio · access unit", focused);
        if inner.is_empty() {
            return;
        }
        let data = view.audio;
        let plane = view.plane();
        let mut rows = vec![
            Line::styled(view.speaker(), ACCENT),
            Line::raw(format!(
                "{} Hz · {} ch",
                data.sample_rate,
                data.channels.len()
            )),
            Line::raw(format!("{} samples/ch", data.samples_per_channel)),
            Line::styled(view.pcm(), ACCENT),
        ];
        let evidence = Evidence::new(&view);
        if let Some(source) = evidence.origins.get(self.origin) {
            let bits = &source.origin.bits;
            rows.push(Line::styled(
                format!(
                    "{} {}/{} · Enter",
                    source.kind,
                    self.origin + 1,
                    evidence.origins.len()
                ),
                ACCENT,
            ));
            rows.push(format!("Record #{}", source.origin.frame_id.0).into());
            rows.push(format!("Bits {}..{}", bits.start, bits.end).into());
        } else {
            rows.push(Line::styled("No source range", DIM));
        }
        if !data.gaps.is_empty() {
            rows.push(Line::styled(
                format!("× {} PCM gaps", data.gaps.len()),
                WARNING,
            ));
        }
        if measured_ranges(&data.gaps, 0..data.samples_per_channel)
            .next()
            .is_some()
        {
            rows.push(format!("Peak {:.6} FS", plane.peak).into());
            rows.push(format!("RMS  {:.6} FS", plane.rms).into());
        } else {
            rows.push(Line::styled("No measured samples", WARNING));
        }
        rows.push(view.spectrum().into());
        if !plane.spectrum.magnitudes.is_empty() {
            rows.push(
                format!(
                    "FFT samples {}..{}",
                    data.spectrum_samples.start, data.spectrum_samples.end
                )
                .into(),
            );
            rows.push(format!("{:.3} Hz/bin", plane.spectrum.bin_hz).into());
        }
        if let Some(probe) = &data.probe {
            rows.push(Line::styled(label(probe.title), ACCENT));
            for (name, value) in probe.fields.iter().take(MAX_FIELDS) {
                rows.push(format!("{} {}", label(name), label(value)).into());
            }
            if evidence.partial {
                rows.push(Line::styled("Partial sample attribution", WARNING));
            }
            if let Some(synthesis) = evidence.synthesis {
                rows.push(label(synthesis.transform).into());
                rows.push(label(synthesis.history).into());
            }
            if let Some(window) = &evidence.window {
                let (current, previous) = window_labels(window.kind);
                rows.push(format!("{current} {}", pcm_level(window.current.value)).into());
                rows.push(match &window.previous {
                    Some(term) => format!("{previous} {}", pcm_level(term.value)).into(),
                    None => Line::styled("No previous window", DIM),
                });
            }
            if evidence.regions.is_empty() && view.sample.is_some() {
                rows.push(Line::styled("No region for sample", DIM));
            }
            for (region, code) in &evidence.regions {
                rows.push(Line::styled(label(&region.label), ACCENT));
                if let Some(scope) = region.channels.scope_label() {
                    rows.push(Line::styled(scope, DIM));
                }
                rows.push(
                    format!("Samples {}..{}", region.samples.start, region.samples.end).into(),
                );
                if let Some(code) = code {
                    rows.push(Line::styled(code.label(), ACCENT));
                }
                for (field, value) in region.fields.iter().take(MAX_FIELDS) {
                    rows.push(format!("{} {}", label(field), label(value)).into());
                }
                for series in region.series.iter().take(MAX_SERIES) {
                    rows.push(
                        format!(
                            "{} · {} {}",
                            label(&series.label),
                            series.values.len(),
                            label(series.axis)
                        )
                        .into(),
                    );
                }
            }
            if evidence.limited {
                rows.push(Line::styled("Evidence display limit", WARNING));
            }
        } else {
            rows.push(Line::styled("No codec probe captured", DIM));
        }
        let mut rows = wrap_lines(rows, inner.width.into());
        self.page = inner.height.into();
        self.top = self.top.min(rows.len().saturating_sub(self.page));
        frame.render_widget(Paragraph::new(rows.split_off(self.top)), inner);
    }
}

struct Origin {
    origin: AudioOrigin,
    kind: &'static str,
}

#[derive(Default)]
struct Evidence<'a> {
    origins: Vec<Origin>,
    regions: Vec<(&'a AudioRegion, Option<AudioSampleCode>)>,
    partial: bool,
    synthesis: Option<AudioSynthesis>,
    window: Option<AudioWindow<f64>>,
    limited: bool,
}

impl<'a> Evidence<'a> {
    fn new(view: &View<'a>) -> Self {
        let mut evidence = Self::default();
        let Some(probe) = &view.audio.probe else {
            return evidence;
        };
        evidence.limited = probe.fields.len() > MAX_FIELDS;
        let mut page = view
            .audio
            .region_page(Some(view.channel), view.sample, 0, MAX_REGIONS);
        evidence.partial = page.partial;
        evidence.synthesis = page.synthesis;
        if let Some(window) = page.window {
            let (current, previous) = window_labels(window.kind);
            evidence.push(&window.current.sources, current);
            if let Some(term) = &window.previous {
                evidence.push(&term.sources, previous);
            }
            evidence.window = Some(window);
        }
        if view.sample.is_some() {
            evidence.limited |= page.next_cursor.is_some();
            for index in page.indices {
                let region = &probe.regions[index];
                evidence.limited |=
                    region.fields.len() > MAX_FIELDS || region.series.len() > MAX_SERIES;
                let code = page.sample_codes.remove(&index);
                if let Some(code) = &code {
                    evidence.push(&code.sources, code.kind.label());
                }
                evidence.regions.push((region, code));
                if !evidence.window.as_ref().is_some_and(|w| {
                    region.sources.iter().all(|src| {
                        w.current
                            .sources
                            .iter()
                            .chain(w.previous.iter().flat_map(|p| p.sources.iter()))
                            .any(|part| part.covers(src))
                    })
                }) {
                    evidence.push(&region.sources, "Region");
                }
            }
        }
        evidence.push(&probe.sources, "Frame");
        evidence
    }

    fn push(&mut self, sources: &[AudioOrigin], kind: &'static str) {
        let remaining = MAX_ORIGINS - self.origins.len();
        self.limited |= sources.len() > remaining;
        self.origins.extend(
            sources
                .iter()
                .take(remaining)
                .filter(|source| !source.bits.is_empty())
                .cloned()
                .map(|origin| Origin { origin, kind }),
        );
    }
}

/// Signed extrema retain narrow peaks. FFT bins already contain linear
/// amplitudes, so a column uses its largest magnitude on a dBFS scale.
fn render_plot(frame: &mut Frame<'_>, area: Rect, view: &View<'_>) {
    if area.is_empty() {
        return;
    }
    let columns = usize::from(area.width);
    let height = area.height - 1;
    let waveform = view.plot == AudioPlot::Waveform;
    let y = |value: f32| -> u16 {
        let level = if waveform {
            0.5 * (value.clamp(-1., 1.) + 1.)
        } else {
            (1. + 20. * value.max(f32::MIN_POSITIVE).log10() / 96.).clamp(0., 1.)
        };
        height - (level * f32::from(height)).round() as u16
    };
    let plane = view.plane();
    for x in 0..columns {
        let bin = bin_samples(x, columns, view.visible.len());
        let start = view.visible.start + bin.start;
        let end = (view.visible.start + bin.end).max(start + 1);
        let active = view.cursor().is_some_and(|i| (start..end).contains(&i));
        let limits = if waveform {
            measured_ranges(&view.audio.gaps, start..end)
                .flat_map(|range| plane.samples[range].iter().copied())
                .fold(None, |bounds: Option<(f32, f32)>, v| {
                    Some(bounds.map_or((v, v), |(lo, hi)| (lo.min(v), hi.max(v))))
                })
        } else {
            let max = plane.spectrum.magnitudes[start..end]
                .iter()
                .copied()
                .fold(0., f32::max);
            Some((0., max))
        };
        let mut put = |row: u16, symbol: &str, style: Style| {
            if let Some(cell) = frame
                .buffer_mut()
                .cell_mut((area.x + x as u16, area.y + row))
            {
                cell.set_symbol(symbol).set_style(style);
            }
        };
        if active {
            for row in 0..=height {
                put(row, "│", DIM);
            }
        }
        if let Some((lo, hi)) = limits {
            let top = y(hi);
            let bottom = y(lo);
            if waveform && (lo > 0. || hi < 0.) {
                put(y(0.), "·", DIM);
            }
            for row in top..=bottom {
                let symbol = if top == bottom { "─" } else { "█" };
                put(row, symbol, if active { SELECTED } else { ACCENT });
            }
        } else {
            put(y(0.), "×", if active { SELECTED } else { WARNING });
        }
    }
}
