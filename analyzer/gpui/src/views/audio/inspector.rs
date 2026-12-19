//! Measurements for the selected access unit. A time-frequency column
//! summarizes multiple windows. Its peak is deliberately kept separate
//! from the single-frame spectrum.
use analyzer_app::{AnalysisView, AppCommand, AudioPlot, AudioScope, StageDataKind};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_decode::{AudioAnalysis, AudioContext, Spectrum};
use gpui::{App, Div, ParentElement, Styled, div, prelude::FluentBuilder as _, px, relative};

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
    let mut section = group().child(heading("帧内电平 · dBFS"));
    let row = |label: &'static str, values: Vec<String>| {
        let caption = values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                if label == "声道" {
                    v.clone()
                } else {
                    format!("{} {v}", channel_name(n, i))
                }
            })
            .collect::<Vec<_>>()
            .join(" · ");
        readout(label, format!("{label} · {caption}"))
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
        .child(row("声道", (0..n).map(|i| channel_name(n, i)).collect()))
        .child(row("峰值", values(|c| dbfs(c.peak))))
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
        .child(row("RMS", values(|c| dbfs(c.rms))))
        .child(row(
            "主频 Hz",
            values(|c| {
                peak_frequency(&c.spectrum).map_or_else(|| "—".to_owned(), |hz| format!("{hz:.1}"))
            }),
        ));
    if analysis
        .channels
        .iter()
        .all(|ch| ch.peak == 0. && ch.rms == 0.)
    {
        section = section.child(note("已解码的所有样本均为零。"));
    } else if analysis.channels.iter().any(|ch| ch.peak >= 1.) {
        section = section.child(note("采样峰值达到或超过满刻度。").text_color(colors::warning()));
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
            "时频图读数",
            "在单帧查看此频点",
            AudioPlot::Spectrum,
            AppCommand::SetSpectrumBin(Some(target)),
        )
    } else {
        (
            "波形读数",
            "在单帧查看此样本",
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
                section.child(note("时频图取窗口内的峰值。单帧幅度谱按最近频点重新测量。"))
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
                .child(heading(format!("样本 {sample}")))
                .child(value("帧内偏移", format!("+{offset:.6} ms")));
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
                "固定频点"
            } else {
                "跟随主峰"
            };
            section = section.child(heading(format!("{mode} {n}"))).child(value(
                "频率",
                format!("{:.3} Hz", n as f32 * spectrum.bin_hz),
            ));
            for (i, ch) in analysis.channels.iter().enumerate() {
                let level = dbfs(*ch.spectrum.magnitudes.get(n)?);
                section = section.child(value(
                    channel_name(analysis.channels.len(), i),
                    format!("{level} dBFS"),
                ));
            }
            section = section.child(note("主频是插值估计值，频点读数取自实际的 FFT 网格。"));
        }
    }
    Some(section)
}

fn neighbors(services: &AppServices, data: &AudioContext, id: FrameId) -> Option<Div> {
    let at = data.spans.binary_search_by_key(&id, |s| s.frame_id).ok()?;
    if data.spans.len() < 2 {
        return None;
    }
    let mut panel = group()
        .child(heading("邻帧电平比较"))
        .child(note(if data.pcm.channels == 2 {
            "窗口内 RMS · 左 / 右 · dBFS"
        } else {
            "窗口内 RMS · 单声道 · dBFS"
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
            panel = panel.child(note(format!("缺口 {gap:.2} ms")).text_color(colors::warning()));
        }
        let frame = span.frame_id;
        let left = data.span_rms(frame, 0)?;
        let right = data.span_rms(frame, 1);
        let levels = right.map_or_else(|| dbfs(left), |r| format!("{} / {}", dbfs(left), dbfs(r)));
        let svc = services.clone();
        panel = panel.child(
            action_row(
                ("neighbor-level", frame.0 as usize),
                format!("音频帧 #{} · RMS {levels} dBFS", frame.0),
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
        .child(heading("选区没有样本"))
        .child(value("开始", format!("{:.3} ms", ms(range.start))))
        .child(value("结束", format!("{:.3} ms", ms(range.end))))
        .child(note(
            "这段时间没有解码 PCM。不能据此判断静音或丢包，也无法测量频率和电平。",
        ));
    for (label, span) in [
        ("前一帧", at.checked_sub(1).and_then(|i| data.spans.get(i))),
        ("后一帧", data.spans.get(at)),
    ] {
        let Some(span) = span else {
            continue;
        };
        let frame = span.frame_id;
        let svc = services.clone();
        panel = panel.child(
            action(label)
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
        return group().child(note("请选择一个音频帧"));
    };
    let focus = tab.audio_focus;
    let mut panel = div().w_full().flex().flex_col().flex_none();
    let mut info = group()
        .child(heading(format!("{} · 编码记录", params.codec)))
        .when_some(params.approx_kbps, |el, rate| {
            el.child(value("记录码率", format!("约 {rate} kbit/s")))
        });
    if let Some((video, delta)) = nearest_video.zip(*av_offset_ms) {
        let svc = services.clone();
        info = info
            .child(value("音频 − 视频 PTS", format!("{delta:+} ms")))
            .child(
                action("audio-nearest-video")
                    .outline()
                    .w_full()
                    .label(format!("查看最近画面 #{}", video.0))
                    .tooltip("按呈现时间取最近的视频帧，后退可返回当前音频位置")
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
                .child(group().child(note("PCM 为空或无效")))
                .child(info);
        }
        Some(Err(reason)) => {
            return panel
                .child(
                    group()
                        .child(heading("无法解码本帧"))
                        .child(note(reason.to_string())),
                )
                .child(info);
        }
        None => {
            return panel
                .child(group().child(note("正在解码样本…")))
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
                .child(heading("解码 PCM"))
                .child(value("采样率", format!("{} Hz", analysis.sample_rate)))
                .child(value(
                    "每声道样本",
                    analysis.samples_per_channel.to_string(),
                ))
                .child(value("单帧时长", format!("{duration:.3} ms"))),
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
