//! Measurements for the selected access unit. A time-frequency column
//! summarizes multiple windows. Its peak is deliberately kept separate
//! from the single-frame spectrum.
use std::borrow::Cow;

use analyzer_app::{AnalysisView, AppCommand, AudioPlot, AudioScope, StageDataKind};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_decode::{AudioAnalysis, AudioContext, Spectrum};
use gpui::{App, Div, ParentElement, Styled, div, prelude::FluentBuilder as _, px, relative};
use rust_i18n::t;

use super::{
    context::probe_description,
    frame::{channel_name, dbfs},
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
    let n = analysis.channels.len();
    let mut section = group().child(heading(t!("audio_levels")));
    let row =
        |id: &'static str, label: Cow<'static, str>, values: Vec<String>, include_channel: bool| {
            let caption = values
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    if !include_channel {
                        v.clone()
                    } else {
                        format!("{} {v}", channel_name(n, i))
                    }
                })
                .collect::<Vec<_>>()
                .join(" · ");
            readout(id, format!("{label} · {caption}"))
                .flex()
                .items_center()
                .w_full()
                .gap_1()
                .text_size(metrics().small)
                .child(
                    div()
                        .w(relative(0.34))
                        .text_color(colors::text_secondary())
                        .child(label),
                )
                .children(values.into_iter().map(|v| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_right()
                        .text_color(colors::text_primary())
                        .child(v)
                }))
        };
    let values = |access: fn(&analyzer_decode::ChannelAnalysis) -> String| {
        analysis.channels.iter().map(access).collect::<Vec<_>>()
    };
    section = section
        .child(row(
            "level-channel",
            t!("audio_channel"),
            (0..n).map(|i| channel_name(n, i)).collect(),
            false,
        ))
        .child(row(
            "level-peak",
            t!("audio_peak"),
            values(|c| dbfs(c.peak)),
            true,
        ))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_1()
                .child(div().w(relative(0.34)))
                .children(
                    analysis
                        .channels
                        .iter()
                        .map(|ch| div().flex_1().child(meter(ch.peak))),
                ),
        )
        .child(row(
            "level-rms",
            "RMS".into(),
            values(|c| dbfs(c.rms)),
            true,
        ))
        .child(row(
            "level-dominant",
            t!("audio_dominant"),
            values(|c| {
                peak_frequency(&c.spectrum).map_or_else(|| "—".to_owned(), |hz| format!("{hz:.1}"))
            }),
            true,
        ));
    if analysis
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
    data: &AudioContext,
    id: FrameId,
    probe: (usize, Option<usize>),
    analysis: &AudioAnalysis,
) -> Option<Div> {
    let (sample, bin) = probe;
    let (source, local) = data.frame_sample(sample)?;
    if source != id
        || data.pcm.sample_rate != analysis.sample_rate
        || local >= analysis.samples_per_channel
    {
        return None;
    }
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
                        svc.dispatch(AppCommand::SetAudioScope(AudioScope::Frame), Some(w), cx);
                        svc.dispatch(AppCommand::SetAudioPlot(mode), Some(w), cx);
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
            for (i, ch) in analysis.channels.iter().enumerate() {
                let v = *ch.samples.get(sample)?;
                section = section.child(value(
                    channel_name(analysis.channels.len(), i),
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
                    channel_name(analysis.channels.len(), i),
                    format!("{level} dBFS"),
                ));
            }
            section = section.child(note(t!("audio_estimate_hint")));
        }
    }
    Some(section)
}

fn neighbors(services: &AppServices, data: &AudioContext, id: FrameId) -> Option<Div> {
    let at = data.spans.binary_search_by_key(&id, |s| s.frame_id).ok()?;
    if data.spans.len() < 2 {
        return None;
    }
    let mut panel =
        group()
            .child(heading(t!("audio_compare")))
            .child(note(if data.pcm.channels == 2 {
                t!("audio_rms_stereo")
            } else {
                t!("audio_rms_mono")
            }));
    let end = (at + 3).min(data.spans.len());
    for (i, span) in data.spans[..end]
        .iter()
        .enumerate()
        .skip(at.saturating_sub(2))
    {
        if i > at.saturating_sub(2)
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
        let left = data.span_rms(frame, 0)?;
        let right = data.span_rms(frame, 1);
        let levels = right.map_or_else(|| dbfs(left), |r| format!("{} / {}", dbfs(left), dbfs(r)));
        let svc = services.clone();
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
                    .child(meter(left))
                    .when_some(right, |el, r| el.child(meter(r))),
            )
            .child(div().flex_none().child(levels))
            .on_click(move |_, w, cx| {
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
    let plot = audio.plot.as_ref()?;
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
        panel = panel.child(
            action(id)
                .outline()
                .label(format!("{label} #{}", frame.0))
                .on_click(move |_, w, cx| {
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

pub(crate) fn measurements(services: &AppServices, cx: &App) -> Div {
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
        Some(Ok(a)) if a.sample_rate > 0 && a.samples_per_channel > 0 && !a.channels.is_empty() => {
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
    let plot = services.audio_context.read(cx).plot.as_ref();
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
        .child(levels(analysis))
        .child(
            group()
                .child(heading(t!("audio_decoded_pcm")))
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
