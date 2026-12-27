//! Measurements for the selected access unit. A time-frequency column
//! summarizes multiple windows. Its peak is deliberately kept separate
//! from the single-frame spectrum.
use std::sync::Arc;

use analyzer_app::{AnalysisView, AppCommand, AudioPlot, AudioScope, StageDataKind};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_playback::{AudioAnalysis, AudioContext, SpanLevels, Spectrum};
use gpui::{App, Div, ParentElement, Styled, div, prelude::FluentBuilder as _, px, relative};
use gpui_kit::component::chart::AreaChart;
use rust_i18n::t;

use super::{
    context::{local_sample, probe_description},
    frame::{channel_index, channel_name, channel_picker, choose_channel, dbfs, layout_name},
    spectrum::{dominant, peak_frequency, strongest_bin},
    waveform::pcm_level,
};
use crate::{
    components::{action, data::action_row, heading, readout},
    design::{colors, layout::InspectorLayout, metrics},
    stores::{AppServices, viewport::ChannelReading},
    widgets::inspector::{
        disclosure, facts, group, headline, note, record, section_title, stack, value,
    },
};

/// Compared bars share one labelled scale. Quiet spectral bins and
/// over-full-scale peaks still have a visible, comparable magnitude.
#[derive(Debug, Clone, Copy)]
struct DbScale {
    low: f32,
    high: f32,
}

impl DbScale {
    const FRAME: Self = Self {
        low: -96.,
        high: 0.,
    };
    fn measured(amplitudes: impl Iterator<Item = f32>, bars: bool) -> Self {
        let mut low = f32::INFINITY;
        let mut high = f32::NEG_INFINITY;
        for amplitude in amplitudes {
            if !amplitude.is_finite() || amplitude < 0. {
                continue;
            }
            if amplitude == 0. {
                low = low.min(Self::FRAME.low);
                continue;
            }
            let db = 20. * amplitude.log10();
            low = low.min(db);
            high = high.max(db);
        }
        if !high.is_finite() {
            return Self::FRAME;
        }
        let low = ((low - 1.) / 6.).floor() * 6.;
        let high = (high / 6.).ceil() * 6.;
        if bars {
            Self {
                low: low.min(Self::FRAME.low),
                high: high.max(0.),
            }
        } else {
            Self {
                low: low.min(high - 12.),
                high,
            }
        }
    }
    fn value(self, v: f32) -> f32 {
        if v > 0. && v.is_finite() {
            (20. * v.log10()).clamp(self.low, self.high)
        } else {
            self.low
        }
    }
    fn width(self, v: f32) -> f32 {
        (self.value(v) - self.low) / (self.high - self.low)
    }
    fn label(self) -> String {
        format!("{:.0} … {:.0}", self.low, self.high.abs())
    }
}

fn meter(peak: f32, rms: Option<f32>, scale: DbScale) -> Div {
    div()
        .w_full()
        .h(px(5.))
        .rounded_sm()
        .relative()
        .bg(colors::border())
        .overflow_hidden()
        .child(
            div()
                .w(relative(scale.width(peak)))
                .h_full()
                .bg(if peak >= 1. {
                    colors::warning()
                } else if rms.is_some() {
                    colors::audio().opacity(0.38)
                } else {
                    colors::audio()
                }),
        )
        .when_some(rms, |el, v| {
            el.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .h_full()
                    .w(relative(scale.width(v)))
                    .bg(colors::audio()),
            )
        })
}

struct Readings<'a> {
    services: &'a AppServices,
    tab: &'a analyzer_app::SessionState,
    analysis: &'a AudioAnalysis,
    channel: usize,
    layout: InspectorLayout,
}

#[derive(Clone, Copy)]
enum Measure {
    Frame,
    Sample(usize),
    Bin(usize),
}

impl Readings<'_> {
    fn picker(&self) -> Div {
        let mut row = div()
            .flex()
            .flex_wrap()
            .gap_x_2()
            .items_center()
            .justify_between()
            .w_full()
            .child(heading(t!("inspector_channel")));
        if self.analysis.channels.len() > 1 {
            row = row.child(channel_picker(
                self.services,
                self.tab,
                self.analysis,
                self.channel,
            ));
        } else {
            row = row.child(note(channel_name(&self.analysis.layout, self.channel)));
        }
        group().child(row)
    }

    fn table(&self, what: Measure) -> Div {
        let analysis = self.analysis;
        let wide = self.layout.content >= 380.;
        let meter_visible = self.layout.content >= 222.;
        let scale = match what {
            Measure::Frame => {
                DbScale::measured(analysis.channels.iter().flat_map(|c| [c.peak, c.rms]), true)
            }
            Measure::Bin(n) => DbScale::measured(
                analysis
                    .channels
                    .iter()
                    .filter_map(|ch| ch.spectrum.magnitudes.get(n).copied()),
                true,
            ),
            Measure::Sample(_) => DbScale::FRAME,
        };
        let label_width = metrics().small * if wide { 8.6 } else { 3.1 };
        let number_width = metrics().small * 4.15;
        let val = |v: String| div().flex_none().w(number_width).text_right().child(v);
        let mut head = div()
            .w_full()
            .flex()
            .items_center()
            .px_1()
            .gap_2()
            .text_size(metrics().small)
            .text_color(colors::text_secondary())
            .child(
                div()
                    .w(label_width)
                    .flex_none()
                    .child(t!("inspector_column")),
            )
            .child(div().flex_1().min_w_0().when(
                meter_visible && !matches!(what, Measure::Sample(_)) && self.layout.content >= 256.,
                |el| el.child(scale.label()),
            ));
        let key = match what {
            Measure::Frame => {
                head = head
                    .child(val(t!("audio_peak").into_owned()))
                    .child(val("RMS".to_owned()));
                "frame-level"
            }
            Measure::Sample(_) => {
                head = head.child(div().child("PCM")).child(val("dBFS".to_owned()));
                "sample-level"
            }
            Measure::Bin(_) => {
                head = head.child(val("dBFS".to_owned()));
                "bin-level"
            }
        };
        let mut list = stack().gap_0().child(head);
        for (i, ch) in analysis.channels.iter().enumerate() {
            let name = channel_name(&analysis.layout, i);
            let Some(reading) = ChannelReading::at(self.tab, analysis, i) else {
                continue;
            };
            let service = self.services.clone();
            let (peak, rms, pcm) = match what {
                Measure::Frame => (ch.peak, Some(ch.rms), None),
                Measure::Sample(n) => {
                    let Some(sample) = analysis.sample(i, n) else {
                        continue;
                    };
                    (sample.abs(), None, Some(sample))
                }
                Measure::Bin(n) => {
                    let Some(&amplitude) = ch.spectrum.magnitudes.get(n) else {
                        continue;
                    };
                    (amplitude, None, None)
                }
            };
            let caption = if let Some(rms) = rms {
                format!(
                    "{} {} · RMS {} dBFS",
                    t!("audio_peak"),
                    dbfs(peak),
                    dbfs(rms)
                )
            } else if let Some(v) = pcm {
                format!("PCM {} · {} dBFS", pcm_level(v), dbfs(peak))
            } else {
                format!("{} dBFS", dbfs(peak))
            };
            let label = if wide {
                name.clone()
            } else {
                analysis.layout.label(i)
            };
            let mut row = action_row((key, i), format!("{name} · {caption}"))
                .px_1()
                .py_1()
                .min_h(metrics().row)
                .text_size(metrics().small)
                .gap_2()
                .when(self.channel == i, |row| {
                    row.bg(colors::accent_dim()).text_color(colors::accent())
                })
                .child(div().w(label_width).flex_none().child(label))
                .on_click(move |_, _, cx| choose_channel(&service, reading.clone(), false, cx));
            if let Some(sample) = pcm {
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_right()
                        .child(pcm_level(sample)),
                );
            } else {
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(meter_visible, |m| m.child(meter(peak, rms, scale))),
                );
            }
            row = row
                .child(val(dbfs(peak)).when(peak >= 1., |v| v.text_color(colors::warning())))
                .when_some(rms, |row, v| row.child(val(dbfs(v))));
            list = list.child(row);
        }
        list
    }

    fn levels(&self) -> Div {
        let analysis = self.analysis;
        let mut section = stack().child(self.table(Measure::Frame));
        if self.layout.content >= 222. {
            section = section.child(note(t!("inspector_meter_note")));
        }
        if analysis.gaps.is_empty()
            && analysis
                .channels
                .iter()
                .all(|ch| ch.peak == 0. && ch.rms == 0.)
        {
            section = section.child(note(t!("audio_silence")));
        } else if analysis.channels.iter().any(|ch| ch.peak >= 1.) {
            section = section.child(note(t!("audio_clipped")).text_color(colors::warning()));
        }
        section
    }

    fn waveform(&self) -> Div {
        let a = self.analysis;
        let Some(n) = self.tab.audio_focus.frame_sample(a.samples_per_channel) else {
            return group().child(note(t!("inspector_measure")));
        };
        let Some(sample) = a.sample(self.channel, n) else {
            return group().child(note(t!("audio_missing")));
        };
        let title = t!("audio_sample_n", sample = n).into_owned();
        let (left, width) = signed_meter(sample);
        let bar = div()
            .w_full()
            .h(px(9.))
            .rounded_sm()
            .relative()
            .overflow_hidden()
            .bg(colors::bg_canvas())
            .child(
                div()
                    .absolute()
                    .h_full()
                    .left(relative(left))
                    .w(relative(width))
                    .bg(if sample.abs() >= 1. {
                        colors::warning()
                    } else {
                        colors::audio()
                    }),
            )
            .child(
                div()
                    .absolute()
                    .h_full()
                    .left(relative(0.5))
                    .w(px(1.))
                    .bg(colors::text_secondary()),
            );
        let scale = div()
            .w_full()
            .flex()
            .justify_between()
            .child(note("−1"))
            .child(note("0"))
            .child(note("+1"));
        let offset = n as f64 * 1000. / f64::from(a.sample_rate);
        group()
            .child(section_title(
                title.clone(),
                format!("{} dBFS", dbfs(sample.abs())),
            ))
            .child(headline(pcm_level(sample)))
            .child(stack().gap_1().child(bar).child(scale))
            .child(facts(
                self.layout,
                [
                    (t!("audio_offset"), format!("+{offset:.6} ms")),
                    (
                        t!("inspector_relative"),
                        format!("{:.2}%", sample.abs() * 100.),
                    ),
                ],
            ))
            .when(a.channels.len() > 1, |s| {
                s.child(disclosure(
                    "audio-same-time",
                    t!("inspector_readings"),
                    title,
                    self.table(Measure::Sample(n)),
                ))
            })
    }

    fn spectrum(&self) -> Div {
        let a = self.analysis;
        let spec = &a.channels[self.channel].spectrum;
        if spec.magnitudes.len() < 2
            || !spec.bin_hz.is_finite()
            || spec.bin_hz <= 0.
            || a.channels.iter().any(|c| {
                c.spectrum.magnitudes.len() != spec.magnitudes.len()
                    || c.spectrum.bin_hz != spec.bin_hz
            })
        {
            return group().child(note(t!("audio_no_spectrum")));
        }
        let fixed = self
            .tab
            .audio_focus
            .bin
            .filter(|&i| i < spec.magnitudes.len());
        let Some(n) = fixed.or_else(|| dominant(a)) else {
            return group().child(note(t!("audio_no_peak")));
        };
        let hz = |bin: usize| f64::from(spec.bin_hz) * bin as f64;
        let title = t!("inspector_fft_channel",bin=n,hz=hz(n):{:.2}).into_owned();
        let mut summary = group()
            .child(section_title(
                title,
                if fixed.is_some() {
                    t!("audio_pin_bin")
                } else {
                    t!("audio_follow")
                },
            ))
            .child(headline(format!("{} dBFS", dbfs(spec.magnitudes[n]))));
        if let Some((peak, _)) = strongest_bin(spec) {
            summary = summary.child(value(
                t!("inspector_peak_bin"),
                format!("{:.2} Hz", hz(peak)),
            ));
            if peak != n {
                let service = self.services.clone();
                summary = summary.child(
                    action("channel-peak-bin")
                        .outline()
                        .label(t!("inspector_locate_peak"))
                        .on_click(move |_, w, cx| {
                            service.dispatch(AppCommand::SetSpectrumBin(Some(peak)), Some(w), cx)
                        }),
                );
            } else {
                summary = summary.child(note(t!("inspector_here_peak")))
            }
        } else {
            summary = summary.child(note(t!("audio_no_peak")))
        }
        summary = summary.child(value(
            t!("inspector_step_hz"),
            format!("{:.3} Hz", spec.bin_hz),
        ));
        let mut info = vec![
            (t!("audio_sample_rate"), format!("{} Hz", a.sample_rate)),
            (
                t!("inspector_window_samples"),
                format!(
                    "{}–{}",
                    a.spectrum_samples.start,
                    a.spectrum_samples.end.saturating_sub(1)
                ),
            ),
        ];
        if let Some(peak) = peak_frequency(spec) {
            info.push((t!("audio_estimated"), format!("{peak:.2} Hz")));
        }
        summary
            .child(heading(t!("inspector_bin_compare")))
            .child(self.table(Measure::Bin(n)))
            .child(disclosure(
                "fft-parameters",
                t!("inspector_pcm_method"),
                t!("inspector_fft", n = (spec.magnitudes.len() - 1) * 2).into_owned(),
                stack()
                    .child(facts(self.layout, info))
                    .child(note(t!("audio_estimate_hint")))
                    .child(note(t!("inspector_hann_note"))),
            ))
    }
}

fn signed_meter(value: f32) -> (f32, f32) {
    let half = value.clamp(-1., 1.) * 0.5;
    (0.5 + half.min(0.), half.abs())
}

/// A context STFT and an access-unit FFT may have different spacings.
fn closest_bin(hz: f64, spectrum: &Spectrum) -> Option<usize> {
    let last = spectrum.magnitudes.len().checked_sub(1)?;
    if last == 0
        || !spectrum.bin_hz.is_finite()
        || spectrum.bin_hz <= 0.
        || !hz.is_finite()
        || hz < 0.
    {
        return None;
    }
    Some(((hz / f64::from(spectrum.bin_hz)).round() as usize).min(last))
}

fn context_probe(
    services: &AppServices,
    data: &Arc<AudioContext>,
    id: FrameId,
    probe: (usize, Option<usize>),
    analysis: &AudioAnalysis,
    channel: usize,
) -> Option<Div> {
    let (sample, bin) = probe;
    let local = local_sample(data, id, sample, analysis)?;
    let (title, label, mode, command) = if let Some(n) = bin {
        let target = closest_bin(data.frequency_hz(n)?, &analysis.channels.first()?.spectrum)?;
        (
            t!("audio_spectrogram_value"),
            t!("audio_inspect_bin"),
            AudioPlot::Spectrum,
            AppCommand::SetSpectrumBin(Some(target)),
        )
    } else {
        (
            t!("audio_waveform_value"),
            t!("audio_inspect_sample"),
            AudioPlot::Waveform,
            AppCommand::SetAudioSample(Some(local)),
        )
    };
    let text = probe_description(data, sample, bin);
    let amplitude = if let Some(n) = bin {
        let q = *data.spectrum_at(sample, channel)?.get(n)?;
        if q == 0 {
            "≤−96 dBFS".to_owned()
        } else {
            format!("{:.1} dBFS", f32::from(q) * 96. / 255. - 96.)
        }
    } else {
        pcm_level(analysis.sample(channel, local)?)
    };
    let label_at = if let Some(n) = bin {
        format!("{:.2} Hz", data.frequency_hz(n)?)
    } else {
        t!("audio_sample_n", sample = local).into_owned()
    };
    let owner = Arc::downgrade(data);
    let svc = services.clone();
    Some(
        group()
            .child(section_title(title, label_at))
            .child(headline(amplitude))
            .child(disclosure(
                "context-all-channels",
                t!("inspector_readings"),
                format!("#{}", id.0),
                readout("audio-time-probe", text.clone())
                    .text_size(metrics().font)
                    .text_color(colors::text_primary())
                    .child(text),
            ))
            .when(bin.is_some(), |section| {
                section.child(note(t!("audio_bin_hint")))
            })
            .child(
                action("open-frame-probe")
                    .outline()
                    .max_w_full()
                    .label(label)
                    .on_click(move |_, w, cx| {
                        let context = svc.audio_context.read(cx);
                        if !context.owns_window(&owner, cx)
                            || context.visible_plot(cx).and_then(|plot| plot.probe) != Some(probe)
                        {
                            return;
                        }
                        svc.dispatch(AppCommand::SetAudioScope(AudioScope::Frame), Some(w), cx);
                        svc.dispatch(AppCommand::SetAudioPlot(mode), Some(w), cx);
                        if bin.is_some() {
                            svc.dispatch(AppCommand::SetAudioSample(Some(local)), Some(w), cx);
                        }
                        svc.dispatch(command.clone(), Some(w), cx);
                    }),
            ),
    )
}

#[derive(Clone, Copy, Debug)]
struct Neighbor {
    frame: FrameId,
    at_ms: f64,
    levels: SpanLevels,
    /// Distinguish an interruption between records from one inside a record.
    before: usize,
    inside: usize,
}

fn neighbor_levels(data: &AudioContext, id: FrameId, channel: usize) -> Vec<Neighbor> {
    let mut first = data.spans.partition_point(|s| s.frame_id < id);
    let mut last = data.spans.partition_point(|s| s.frame_id <= id);
    if first == last || data.pcm.sample_rate == 0 {
        return Vec::new();
    }
    for _ in 0..2 {
        if first > 0 {
            first -= data.frame_spans(data.spans[first - 1].frame_id).len()
        }
        if let Some(next) = data.spans.get(last) {
            last += data.frame_spans(next.frame_id).len()
        }
    }
    let mut rows = Vec::new();
    let mut end = None;
    for spans in data.spans[first..last].chunk_by(|a, b| a.frame_id == b.frame_id) {
        let frame = spans[0].frame_id;
        let start = spans[0].samples.start;
        let Some(levels) = data.span_levels(frame, channel) else {
            // An invalid interval must not be silently bridged by a line.
            return Vec::new();
        };
        let at_ms =
            data.start_us as f64 / 1000. + start as f64 * 1000. / f64::from(data.pcm.sample_rate);
        let before = end.map_or(0, |e| start.saturating_sub(e));
        let inside = spans
            .windows(2)
            .map(|w| w[1].samples.start.saturating_sub(w[0].samples.end))
            .sum();
        rows.push(Neighbor {
            frame,
            at_ms,
            levels,
            before,
            inside,
        });
        end = spans.last().map(|s| s.samples.end);
    }
    rows
}

fn connected(rows: &[Neighbor], i: usize) -> &[Neighbor] {
    let separate =
        |left: Neighbor, right: Neighbor| right.before > 0 || left.inside > 0 || right.inside > 0;
    let (mut first, mut last) = (i, i);
    while first > 0 && !separate(rows[first - 1], rows[first]) {
        first -= 1
    }
    while last + 1 < rows.len() && !separate(rows[last], rows[last + 1]) {
        last += 1
    }
    &rows[first..=last]
}

fn trend(rows: &[Neighbor], layout: InspectorLayout) -> Div {
    let scale = DbScale::measured(
        rows.iter()
            .flat_map(|row| [row.levels.peak, row.levels.rms]),
        false,
    );
    let chart = AreaChart::new(rows.iter().copied())
        .id("neighbor-level-trend")
        .accessibility_label(t!("audio_compare"))
        .appear(false)
        .x(|d| format!("#{}", d.frame.0))
        .y(move |d| scale.value(d.levels.peak))
        .name(t!("audio_peak"))
        .linear()
        .stroke(colors::delta())
        .fill(colors::delta().opacity(0.10))
        .y(move |d| scale.value(d.levels.rms))
        .name("RMS")
        .linear()
        .stroke(colors::audio())
        .fill(colors::audio().opacity(0.14))
        .tooltip_value(|d, series, _| {
            format!(
                "{} dBFS",
                dbfs(if series == 0 {
                    d.levels.peak
                } else {
                    d.levels.rms
                })
            )
            .into()
        })
        .y_domain(scale.low, scale.high)
        .y_axis(true)
        .y_padding(0., 0.)
        .y_tick_count(3)
        .x_tick_count(if layout.content >= 330. {
            rows.len()
        } else {
            2
        });
    let tag = |label: gpui::SharedString, color| {
        div()
            .flex()
            .items_center()
            .gap_1()
            .child(div().size(px(8.)).rounded_sm().bg(color))
            .child(note(label))
    };
    stack()
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex_none()
                .h(px(112.))
                .child(chart),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .flex_wrap()
                .child(tag(t!("audio_peak").into_owned().into(), colors::delta()))
                .child(tag("RMS".into(), colors::audio()))
                .child(note(t!("inspector_record_order"))),
        )
}

/// The x axis enumerates records, not seconds. The table retains exact times
/// and partial-frame measurements even when a line would bridge missing PCM.
fn neighbors(readings: &Readings<'_>, data: &Arc<AudioContext>, id: FrameId) -> Option<Div> {
    if data.pcm.layout != readings.analysis.layout
        || data.pcm.sample_rate != readings.analysis.sample_rate
    {
        return None;
    }
    let rows = neighbor_levels(data, id, readings.channel);
    let i = rows.iter().position(|v| v.frame == id)?;
    let visible = connected(&rows, i);
    let mut panel = group().child(section_title(t!("audio_compare"), "dBFS"));
    if i > 0
        && visible.first()?.frame != id
        && rows[i - 1].levels.peak > 0.
        && rows[i].levels.peak > 0.
    {
        let change = 20. * (rows[i].levels.peak.log10() - rows[i - 1].levels.peak.log10());
        let caption = if change.abs() < 0.05 {
            t!("inspector_prev_close")
        } else {
            t!("inspector_prev_level", delta = format!("{change:+.1}"))
        };
        panel = panel.child(heading(caption));
    }
    if visible.len() > 1 {
        panel = panel.child(trend(visible, readings.layout));
    }
    let show_time = readings.layout.content >= 268.;
    let number = |v: String| div().w(metrics().small * 4.25).text_right().child(v);
    let mut table = stack().gap_0().child(
        div()
            .w_full()
            .flex()
            .items_center()
            .px_1()
            .gap_2()
            .text_size(metrics().small)
            .text_color(colors::text_secondary())
            .child(div().flex_1().child(t!("inspector_record")))
            .when(show_time, |r| {
                r.child(
                    div()
                        .w(metrics().small * 7.0)
                        .text_right()
                        .child(t!("inspector_start_ms")),
                )
            })
            .child(number(t!("audio_peak").into_owned()))
            .child(number("RMS".into())),
    );
    for row in rows {
        let frame = row.frame;
        let peak = dbfs(row.levels.peak);
        let rms = dbfs(row.levels.rms);
        let title = format!(
            "#{} · {:.3} ms · {} {peak} · RMS {rms} dBFS",
            frame.0,
            row.at_ms,
            t!("audio_peak")
        );
        let svc = readings.services.clone();
        let owner = Arc::downgrade(data);
        if row.before > 0 {
            let gap = row.before as f64 * 1000. / f64::from(data.pcm.sample_rate);
            table =
                table.child(note(t!("audio_gap",duration=gap:{:.2})).text_color(colors::warning()));
        }
        table = table.child(
            action_row(("neighbor-level", frame.0 as usize), title)
                .px_1()
                .py_1()
                .min_h(metrics().row)
                .text_size(metrics().small)
                .gap_2()
                .when(id == frame, |el| {
                    el.bg(colors::selected()).text_color(colors::accent())
                })
                .child(div().flex_1().child(format!("#{}", frame.0)))
                .when(show_time, |r| {
                    r.child(
                        div()
                            .w(metrics().small * 7.)
                            .text_right()
                            .child(format!("{:.3}", row.at_ms)),
                    )
                })
                .child(number(peak))
                .child(number(rms))
                .on_click(move |_, w, cx| {
                    if svc.audio_context.read(cx).owns_window(&owner, cx) {
                        svc.dispatch(
                            AppCommand::SelectAnchor(EntityAnchor::Frame(frame)),
                            Some(w),
                            cx,
                        )
                    }
                }),
        );
        if row.inside > 0 {
            table = table.child(
                note(t!("inspector_skipped", count = row.inside)).text_color(colors::warning()),
            );
        }
    }
    Some(panel.child(table).child(note(t!("inspector_visible_pcm"))))
}

/// A selection inside a gap has no level readings, even if the semantic
/// anchor still points at the last frame. Keep a way out on either side.
pub(crate) fn gap(services: &AppServices, cx: &App) -> Option<Div> {
    let audio = services.audio_context.read(cx);
    let plot = audio.visible_plot(cx)?;
    let range = plot.gap_selection()?;
    let data = &plot.data;
    let ms = |i: usize| {
        data.start_us as f64 / 1000. + i as f64 * 1000. / f64::from(data.pcm.sample_rate)
    };
    let at = data
        .spans
        .partition_point(|span| span.samples.end <= range.start);
    let mut panel = group()
        .child(heading(t!("audio_empty")))
        .child(value(
            t!("audio_start"),
            format!("{:.3} ms", ms(range.start)),
        ))
        .child(value(t!("audio_end"), format!("{:.3} ms", ms(range.end))))
        .child(note(t!("audio_missing")));
    for (id, label, span) in [
        (
            "audio-prev-frame",
            t!("audio_prev_frame"),
            at.checked_sub(1).and_then(|i| data.spans.get(i)),
        ),
        (
            "audio-next-frame",
            t!("audio_next_frame"),
            data.spans.get(at),
        ),
    ] {
        let Some(span) = span else {
            continue;
        };
        let frame = span.frame_id;
        let svc = services.clone();
        let owner = Arc::downgrade(data);
        let gap = range.clone();
        panel = panel.child(
            action(id)
                .outline()
                .label(format!("{label} #{}", frame.0))
                .on_click(move |_, w, cx| {
                    let context = svc.audio_context.read(cx);
                    if !context.owns_window(&owner, cx)
                        || context
                            .visible_plot(cx)
                            .and_then(|p| p.gap_selection())
                            .as_ref()
                            != Some(&gap)
                    {
                        return;
                    }
                    svc.audio_context
                        .update(cx, |audio, cx| audio.select(None, cx));
                    svc.dispatch(
                        AppCommand::SelectAnchor(EntityAnchor::Frame(frame)),
                        Some(w),
                        cx,
                    );
                }),
        );
    }
    Some(panel)
}

pub(crate) fn measurements(
    services: &AppServices,
    contributions: impl IntoIterator<Item = gpui::AnyElement>,
    layout: InspectorLayout,
    cx: &App,
) -> Div {
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let StageDataKind::Audio {
        frame_id,
        params,
        nearest_video,
        av_offset_ms,
    } = &tab.stage_data
    else {
        return group().child(note(t!("audio_select")));
    };
    let focus = tab.audio_focus;
    let mut panel = div().w_full().flex().flex_col().flex_none();
    let decoded = match store.active_audio_analysis() {
        Some(Ok(a))
            if a.samples_per_channel > 0
                && analyzer_playback::frame::measured_ranges(&a.gaps, 0..a.samples_per_channel)
                    .next()
                    .is_none() =>
        {
            Err(group().child(note(t!("audio_missing"))))
        }
        Some(Ok(a))
            if a.sample_rate > 0
                && a.samples_per_channel > 0
                && !a.channels.is_empty()
                && a.channels.len() == a.layout.len() =>
        {
            Ok(a)
        }
        Some(Ok(_)) => Err(group().child(note(t!("audio_bad_pcm")))),
        Some(Err(reason)) => Err(group()
            .child(heading(t!("audio_decode_failed")))
            .child(note(reason.to_string()))),
        None => Err(group().child(note(t!("audio_decoding_samples")))),
    };
    let mut extra = Vec::new();
    if decoded.is_err() {
        if let Some(rate) = params.sample_rate {
            extra.push((t!("audio_sample_rate"), format!("{rate} Hz")));
        }
        if let Some(channels) = params.declared_channels(tab.decode_program) {
            extra.push((t!("inspector_channels"), channels.to_string()));
        }
        if let Some(us) = params.duration_us.and_then(|v| i64::try_from(v).ok()) {
            extra.push((t!("audio_duration"), analyzer_app::format_micros(us)));
        }
    }
    if let Some(rate) = params.approx_kbps {
        extra.push((
            t!("audio_bitrate"),
            t!("audio_rate", rate = rate).into_owned(),
        ));
    }
    let nearest = nearest_video.zip(*av_offset_ms);
    if let Some((_, delta)) = nearest {
        extra.push((t!("audio_delta_pts"), format!("{delta:+} ms")));
    }
    let link = nearest.map(|(video, _)| {
        let svc = services.clone();
        action("audio-nearest-video")
            .outline()
            .max_w_full()
            .label(t!("audio_nearest", frame = video.0).into_owned())
            .tooltip(t!("audio_nearest_hint"))
            .on_click(move |_, w, cx| {
                svc.dispatch(
                    AppCommand::OpenInView {
                        view: AnalysisView::Video,
                        anchor: EntityAnchor::Frame(video),
                    },
                    Some(w),
                    cx,
                )
            })
    });
    let info = record(
        tab,
        *frame_id,
        layout,
        t!("audio_record", record = params.codec).into_owned(),
        extra,
        link,
    );
    let analysis = match decoded {
        Ok(analysis) => analysis,
        Err(status) => return panel.child(status).child(info),
    };
    let selected = channel_index(services, tab, analysis, cx);
    let readings = Readings {
        services,
        tab,
        analysis,
        channel: selected,
        layout,
    };
    let context = focus.scope == AudioScope::Context;
    panel = panel.child(readings.picker());
    let single = store.engine.secondary_tab().is_none();
    let spectrum = single && !context && focus.plot == AudioPlot::Spectrum;
    if single {
        if context {
            if let Some(plot) = services.audio_context.read(cx).visible_plot(cx) {
                if let Some(probe) = plot.probe {
                    panel = panel.children(context_probe(
                        services, &plot.data, *frame_id, probe, analysis, selected,
                    ));
                }
                panel = panel.children(neighbors(&readings, &plot.data, *frame_id));
            }
        } else if spectrum {
            panel = panel.child(readings.spectrum());
        } else {
            panel = panel.child(readings.waveform());
        }
    }
    let duration = analysis.samples_per_channel as f64 * 1000. / f64::from(analysis.sample_rate);
    let pcm = facts(
        layout,
        [
            (t!("audio_layout"), layout_name(&analysis.layout)),
            (
                t!("audio_sample_rate"),
                format!("{} Hz", analysis.sample_rate),
            ),
            (
                t!("audio_samples_per_channel"),
                analysis.samples_per_channel.to_string(),
            ),
            (t!("audio_duration"), format!("{duration:.3} ms")),
        ],
    );
    if spectrum {
        panel = panel.child(group().child(disclosure(
            "full-frame-levels",
            t!("inspector_current_level"),
            format!("{} dBFS", dbfs(analysis.channels[selected].peak)),
            readings.levels(),
        )));
    } else {
        panel = panel.child(
            group()
                .child(section_title(t!("inspector_current_level"), "dBFS"))
                .child(readings.levels()),
        )
    }
    panel
        .children(contributions)
        .child(group().child(disclosure(
            "pcm-parameters",
            t!("audio_decoded_pcm"),
            format!(
                "{} · {} Hz",
                layout_name(&analysis.layout),
                analysis.sample_rate
            ),
            pcm,
        )))
        .child(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn context_bin_is_translated_in_hertz_not_by_ordinal() {
        let s = Spectrum {
            bin_hz: 23.4375,
            magnitudes: vec![0.; 1025],
            peak_hz: None,
        };
        assert_eq!(closest_bin(46.875, &s), Some(2));
        assert_eq!(closest_bin(24000., &s), Some(1024));
        assert_eq!(closest_bin(f64::NAN, &s), None);
        assert_eq!(closest_bin(46.875, &Spectrum::default()), None);
    }
    #[test]
    fn meter_uses_the_declared_range() {
        for (peak, fraction) in [
            (0., 0.),
            (f32::NAN, 0.),
            (1., 1.),
            (1.3, 1.),
            (10_f32.powf(-48. / 20.), 0.5),
        ] {
            assert!((DbScale::FRAME.width(peak) - fraction).abs() < 1e-5);
        }
    }

    #[test]
    fn shared_range_keeps_quiet_bins_and_overloads_distinct_from_silence() {
        let values = [0., 1e-8, 1e-6, 1., 1.25];
        let scale = DbScale::measured(values.into_iter(), true);
        assert!(scale.low < -160. && scale.high > 0.);
        assert_eq!(scale.width(0.), 0.);
        assert!(
            values
                .windows(2)
                .all(|v| scale.width(v[0]) < scale.width(v[1]))
        );
        let silent = DbScale::measured([0., f32::NAN].into_iter(), false);
        assert_eq!(silent.width(0.), 0.);
        let tone = DbScale::measured([0.1, 0.1].into_iter(), false);
        assert!(tone.high - tone.low >= 12. && tone.low < -20. && tone.high >= -20.);
        assert_eq!(signed_meter(-0.5), (0.25, 0.25));
        assert_eq!(signed_meter(0.), (0.5, 0.));
        assert_eq!(signed_meter(1.2), (0.5, 0.5));
        assert_eq!(signed_meter(-1.2), (0., 0.5));
    }

    #[test]
    fn neighbors_are_bounded_by_frames_and_the_chart_stops_at_both_kinds_of_gap() {
        use analyzer_playback::{AudioSpan, ChannelLayout, DecodedAudioChunk};
        let span = |frame, first_sample, samples| AudioSpan {
            frame_id: FrameId(frame),
            first_sample,
            samples,
        };
        let mut data = AudioContext {
            start_us: -2_000,
            pcm: DecodedAudioChunk {
                gaps: vec![2..3, 6..7],
                sample_rate: 1000,
                layout: ChannelLayout::stereo(),
                probe: None,
                samples: [1., 0.9, 7., 0.5, 0.25, 0., 9., -0.75, 0.5, 1.]
                    .into_iter()
                    .flat_map(|v| [0., v])
                    .collect(),
            },
            spans: vec![
                span(1, 0, 0..1),
                span(3, 0, 1..2),
                span(5, 0, 3..4),
                span(6, 0, 4..5),
                span(10, 0, 5..6),
                span(10, 2, 7..8),
                span(11, 0, 8..9),
                span(12, 0, 9..10),
            ],
            channels: vec![],
            columns: 0,
            bins: 0,
            skipped: 0,
        };
        let rows = neighbor_levels(&data, FrameId(6), 1);
        assert_eq!(
            rows.iter().map(|r| r.frame.0).collect::<Vec<_>>(),
            [3, 5, 6, 10, 11]
        );
        assert_eq!(rows[1].before, 1);
        assert_eq!(rows[1].at_ms, 1.);
        assert_eq!(rows[3].inside, 1);
        assert_eq!(rows[3].levels.peak, 0.75);
        assert!((rows[3].levels.rms - 0.75 / 2f32.sqrt()).abs() < 1e-6);
        assert_eq!(connected(&rows, 2).len(), 2);
        assert_eq!(connected(&rows, 3).len(), 1);
        assert_eq!(neighbor_levels(&data, FrameId(6), 0)[2].levels.peak, 0.);
        assert!(neighbor_levels(&data, FrameId(7), 1).is_empty());
        assert!(neighbor_levels(&data, FrameId(6), 2).is_empty());
        data.pcm.samples[9] = f32::NAN;
        assert!(neighbor_levels(&data, FrameId(6), 1).is_empty());
    }
}
