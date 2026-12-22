//! Measurements for the selected access unit. A time-frequency column
//! summarizes multiple windows. Its peak is deliberately kept separate
//! from the single-frame spectrum.
use std::sync::Arc;

use analyzer_app::{AnalysisView, AppCommand, AudioPlot, AudioScope, StageDataKind};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_playback::{AudioAnalysis, AudioContext, Spectrum};
use gpui::{App, Div, ParentElement, Styled, div, prelude::FluentBuilder as _, px, relative};
use rust_i18n::t;

use super::{
    context::{local_sample, probe_description},
    frame::{channel_name, dbfs, layout_name},
    spectrum::{dominant, peak_frequency},
    waveform::pcm_level,
};
use crate::{
    components::{action, data::action_row, heading, readout},
    design::{colors, metrics},
    stores::AppServices,
    widgets::inspector::{group, note, value},
};

fn level_width(peak: f32) -> f32 {
    if !peak.is_finite() || peak <= 0. {
        return 0.;
    }
    (1. + 20. * peak.log10() / 96.).clamp(0., 1.)
}

fn meter(peak: f32) -> Div {
    div()
        .w_full()
        .h(px(5.))
        .rounded_sm()
        .bg(colors::border())
        .overflow_hidden()
        .child(
            div()
                .w(relative(level_width(peak)))
                .h_full()
                .bg(if peak >= 1. {
                    colors::warning()
                } else {
                    colors::audio()
                }),
        )
}

fn levels(analysis: &AudioAnalysis) -> Div {
    // A row per channel keeps numeric readings legible in narrow inspectors.
    let mut section = group().child(heading(t!("audio_levels")));
    for (i, ch) in analysis.channels.iter().enumerate() {
        let label = channel_name(&analysis.layout, i);
        let peak = dbfs(ch.peak);
        let rms = dbfs(ch.rms);
        let hz =
            peak_frequency(&ch.spectrum).map_or_else(|| "—".to_owned(), |hz| format!("{hz:.1} Hz"));
        let caption = format!("{} {peak} · RMS {rms} dBFS · {hz}", t!("audio_peak"));
        section = section.child(
            readout(("audio-channel-level", i), format!("{label} · {caption}"))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(2.))
                .w_full()
                .text_size(metrics().small)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_between()
                        .gap_x_2()
                        .child(div().text_color(colors::text_primary()).child(label))
                        .child(div().text_color(colors::text_secondary()).child(caption)),
                )
                .child(meter(ch.peak)),
        );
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
    let owner = Arc::downgrade(data);
    let svc = services.clone();
    Some(
        group()
            .child(heading(title))
            .child(
                readout("audio-time-probe", text.clone())
                    .text_size(metrics().font)
                    .text_color(colors::text_primary())
                    .child(text),
            )
            .when(bin.is_some(), |section| {
                section.child(note(t!("audio_bin_hint")))
            })
            .child(
                action("open-frame-probe")
                    .outline()
                    .w_full()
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

fn frame_probe(analysis: &AudioAnalysis, focus: analyzer_app::AudioFocus) -> Option<Div> {
    let mut section = group();
    match focus.plot {
        AudioPlot::Waveform => {
            let sample = focus.sample.filter(|&n| n < analysis.samples_per_channel)?;
            let offset = sample as f64 * 1000. / f64::from(analysis.sample_rate);
            section = section
                .child(heading(t!("audio_sample_n", sample = sample).into_owned()))
                .child(value(t!("audio_offset"), format!("+{offset:.6} ms")));
            if analysis.sample(0, sample).is_none() {
                return Some(section.child(note(t!("audio_missing"))));
            }
            for i in 0..analysis.channels.len() {
                let v = analysis.sample(i, sample)?;
                section = section.child(value(
                    channel_name(&analysis.layout, i),
                    format!("{} · {} dBFS", pcm_level(v), dbfs(v.abs())),
                ));
            }
        }
        AudioPlot::Spectrum => {
            let spectrum = &analysis.channels.first()?.spectrum;
            let fixed = focus.bin.filter(|&n| n < spectrum.magnitudes.len());
            let n = fixed.or_else(|| dominant(analysis))?;
            let mode = if fixed.is_some() {
                t!("audio_pin_bin")
            } else {
                t!("audio_follow")
            };
            section = section.child(heading(format!("{mode} {n}"))).child(value(
                t!("audio_frequency"),
                format!("{:.3} Hz", n as f32 * spectrum.bin_hz),
            ));
            for (i, ch) in analysis.channels.iter().enumerate() {
                let level = dbfs(*ch.spectrum.magnitudes.get(n)?);
                section = section.child(value(
                    channel_name(&analysis.layout, i),
                    format!("{level} dBFS"),
                ));
            }
            section = section.child(note(t!("audio_estimate_hint")));
        }
    }
    Some(section)
}

fn neighbors(services: &AppServices, data: &Arc<AudioContext>, id: FrameId) -> Option<Div> {
    let mut first = data.spans.partition_point(|s| s.frame_id < id);
    let mut last = data.spans.partition_point(|s| s.frame_id <= id);
    if first == last || last - first == data.spans.len() {
        return None;
    }
    // Compare up to two distinct frames on either side even if a packet
    // contains several measured runs separated by missing audio.
    for _ in 0..2 {
        if first > 0 {
            first -= data.frame_spans(data.spans[first - 1].frame_id).len();
        }
        if let Some(next) = data.spans.get(last) {
            last += data.frame_spans(next.frame_id).len();
        }
    }
    let layout = &data.pcm.layout;
    let mut panel = group().child(heading(t!("audio_compare"))).child(note(
        t!("audio_rms_layout", layout = layout_name(layout)).into_owned(),
    ));
    for (i, span) in data.spans[..last].iter().enumerate().skip(first) {
        if i > first
            && let Some(prev) = data.spans.get(i - 1)
            && span.samples.start > prev.samples.end
        {
            let gap = (span.samples.start - prev.samples.end) as f64 * 1000.
                / f64::from(data.pcm.sample_rate);
            panel = panel.child(
                note(t!("audio_gap", duration = gap : {:.2}).into_owned())
                    .text_color(colors::warning()),
            );
        }
        let frame = span.frame_id;
        if i > first && data.spans[i - 1].frame_id == frame {
            continue;
        }
        let readings = (0..layout.len())
            .map(|channel| data.span_rms(frame, channel))
            .collect::<Option<Vec<_>>>()?;
        let levels = readings
            .iter()
            .enumerate()
            .map(|(i, v)| format!("{} {}", layout.label(i), dbfs(*v)))
            .collect::<Vec<_>>()
            .join(" · ");
        let svc = services.clone();
        let owner = Arc::downgrade(data);
        panel = panel.child(
            action_row(
                ("neighbor-level", frame.0 as usize),
                t!("audio_frame_levels", rms = levels, frame = frame.0).into_owned(),
            )
            .px_1()
            .py_1()
            .min_h(metrics().row)
            .text_size(metrics().small)
            .when(id == frame, |el| {
                el.bg(colors::selected()).text_color(colors::accent())
            })
            .child(div().flex_none().child(format!("#{}", frame.0)))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .min_w_0()
                    .flex_col()
                    .gap(px(2.))
                    .children(readings.into_iter().enumerate().map(|(i, rms)| {
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().w(metrics().font * 3.).child(layout.label(i)))
                            .child(div().flex_1().min_w_0().child(meter(rms)))
                            .child(div().w(metrics().font * 3.5).text_right().child(dbfs(rms)))
                    })),
            )
            .on_click(move |_, w, cx| {
                if !svc.audio_context.read(cx).owns_window(&owner, cx) {
                    return;
                }
                svc.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Frame(frame)),
                    Some(w),
                    cx,
                )
            }),
        );
    }
    Some(panel)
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
    let mut info = group()
        .child(heading(
            t!("audio_record", record = params.codec).into_owned(),
        ))
        .when_some(params.approx_kbps, |el, rate| {
            el.child(value(
                t!("audio_bitrate"),
                t!("audio_rate", rate = rate).into_owned(),
            ))
        });
    if let Some((video, delta)) = nearest_video.zip(*av_offset_ms) {
        let svc = services.clone();
        info = info
            .child(value(t!("audio_delta_pts"), format!("{delta:+} ms")))
            .child(
                action("audio-nearest-video")
                    .outline()
                    .w_full()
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
                    }),
            );
    }
    let analysis = match store.active_audio_analysis() {
        Some(Ok(a))
            if a.sample_rate > 0
                && a.samples_per_channel > 0
                && !a.channels.is_empty()
                && a.channels.len() == a.layout.len() =>
        {
            a
        }
        Some(Ok(_)) => {
            return panel
                .child(group().child(note(t!("audio_bad_pcm"))))
                .child(info);
        }
        Some(Err(reason)) => {
            return panel
                .child(
                    group()
                        .child(heading(t!("audio_decode_failed")))
                        .child(note(reason.to_string())),
                )
                .child(info);
        }
        None => {
            return panel
                .child(group().child(note(t!("audio_decoding_samples"))))
                .child(info);
        }
    };
    let plot = services.audio_context.read(cx).visible_plot(cx);
    let context = focus.scope == AudioScope::Context;
    if store.engine.secondary_tab().is_none() {
        if context {
            if let Some(plot) = plot
                && let Some(probe) = plot.probe
            {
                panel = panel.children(context_probe(
                    services, &plot.data, *frame_id, probe, analysis,
                ));
            }
        } else {
            panel = panel.children(frame_probe(analysis, focus));
        }
    }
    let duration = analysis.samples_per_channel as f64 * 1000. / f64::from(analysis.sample_rate);
    panel = panel
        .children(contributions)
        .child(levels(analysis))
        .child(
            group()
                .child(heading(t!("audio_decoded_pcm")))
                .child(value(t!("audio_layout"), layout_name(&analysis.layout)))
                .child(value(
                    t!("audio_sample_rate"),
                    format!("{} Hz", analysis.sample_rate),
                ))
                .child(value(
                    t!("audio_samples_per_channel"),
                    analysis.samples_per_channel.to_string(),
                ))
                .child(value(t!("audio_duration"), format!("{duration:.3} ms"))),
        )
        .child(info);
    if context && let Some(plot) = plot {
        panel = panel.children(neighbors(services, &plot.data, *frame_id));
    }
    panel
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
            assert!((level_width(peak) - fraction).abs() < 1e-5);
        }
    }
}
