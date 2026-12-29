//! Per-channel time and frequency measurements for one decoded access unit.
use std::borrow::Cow;

use super::spectrum::{frequency_axis, peak_frequency, spectrum_control, spectrum_trace};
use super::waveform::{pcm_level, waveform};
use super::*;
use crate::stores::viewport::ChannelReading;
use analyzer_playback::{AudioAnalysis, ChannelAnalysis, ChannelLayout, Speaker};
use gpui_kit::component::{
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
};
use rust_i18n::t;
pub(super) fn dbfs(value: f32) -> String {
    if !value.is_finite() || value < 0. {
        return "—".to_owned();
    }
    if value == 0. {
        return "−∞".to_owned();
    }
    let db = 20. * value.log10();
    if db.abs() < 0.05 {
        "0.0".to_owned()
    } else {
        format!("{db:.1}")
    }
}

/// The preview has its own cursor. Only the explicit "View audio" action
/// transfers it to the full inspector.
pub(crate) fn channel_index(
    services: &AppServices,
    tab: &analyzer_app::SessionState,
    analysis: &AudioAnalysis,
    cx: &App,
) -> usize {
    let vp = services.viewport.read(cx);
    let reading = if tab.analysis_view == AnalysisView::Timing {
        &vp.preview_reading
    } else {
        &vp.audio_reading
    };
    reading
        .as_ref()
        .and_then(|r| r.resolve(tab, analysis))
        .unwrap_or(0)
}

pub(crate) fn choose_channel(
    services: &AppServices,
    reading: ChannelReading,
    preview: bool,
    cx: &mut App,
) {
    let store = services.engine.read(cx);
    let Some(tab) = store.engine.try_active_tab() else {
        return;
    };
    let Some(Ok(analysis)) = store.audio_for(tab) else {
        return;
    };
    if reading.resolve(tab, analysis).is_none() {
        return;
    }
    services.viewport.update(cx, |vp, cx| {
        let cursor = if preview {
            &mut vp.preview_reading
        } else {
            &mut vp.audio_reading
        };
        if cursor.as_ref() != Some(&reading) {
            *cursor = Some(reading);
            cx.notify()
        }
    });
}

pub(super) fn channel_picker(
    services: &AppServices,
    tab: &analyzer_app::SessionState,
    analysis: &AudioAnalysis,
    index: usize,
) -> impl IntoElement + use<> {
    let preview = tab.analysis_view == AnalysisView::Timing;
    let entries = (0..analysis.channels.len())
        .filter_map(|i| {
            Some((
                channel_name(&analysis.layout, i),
                ChannelReading::at(tab, analysis, i)?,
            ))
        })
        .collect::<Vec<_>>();
    let svc = services.clone();
    crate::components::action(if preview {
        "preview-channel"
    } else {
        "inspector-channel"
    })
    .max_w_full()
    .label(channel_name(&analysis.layout, index))
    .tooltip(t!("inspector_channel_hint"))
    .dropdown_caret(entries.len() > 1)
    .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |mut menu, _, _| {
        for (name, item) in entries.iter().cloned() {
            let svc = svc.clone();
            menu = menu.item(
                PopupMenuItem::new(name)
                    .checked(item.index == index)
                    .on_click(move |_, _, cx| choose_channel(&svc, item.clone(), preview, cx)),
            );
        }
        menu
    })
}

pub(super) fn render_pcm(
    services: &AppServices,
    panel: gpui::Div,
    toolbar: gpui::Div,
    cx: &App,
) -> AnyElement {
    render_channels(
        services,
        services.engine.read(cx).active_tab(),
        panel,
        toolbar,
        false,
        cx,
    )
}

pub(crate) fn compare(
    services: &AppServices,
    tab: &analyzer_app::SessionState,
    cx: &App,
) -> AnyElement {
    let panel = div()
        .size_full()
        .p_2()
        .flex()
        .flex_col()
        .gap_2()
        .text_color(colors::text_secondary());
    let toolbar = div().flex().flex_none().flex_wrap().items_center().gap_2();
    panel
        .child(render_channels(
            services,
            tab,
            div().w_full().flex_none().flex().flex_col().gap_2(),
            toolbar,
            true,
            cx,
        ))
        .overflow_y_scrollbar()
        .id(("compare-audio", tab.id.0 as usize))
        .into_any_element()
}

fn render_channels(
    services: &AppServices,
    tab: &analyzer_app::SessionState,
    panel: gpui::Div,
    toolbar: gpui::Div,
    comparing: bool,
    cx: &App,
) -> AnyElement {
    let result = services.engine.read(cx).audio_for(tab);
    let analysis = match result {
        None => {
            return panel
                .child(toolbar)
                .child(t!("audio_decoding"))
                .into_any_element();
        }
        Some(Err(reason)) => {
            return panel
                .child(toolbar)
                .child(
                    div()
                        .text_color(colors::warning())
                        .child(t!("audio_no_pcm")),
                )
                .child(reason.to_string())
                .into_any_element();
        }
        Some(Ok(analysis)) => analysis,
    };
    if analysis.sample_rate == 0
        || analysis.samples_per_channel == 0
        || analysis.channels.is_empty()
        || analysis.channels.len() != analysis.layout.len()
        || analysis.channels.iter().any(|ch| {
            ch.samples.len() != analysis.samples_per_channel
                || !ch.rms.is_finite()
                || !ch.peak.is_finite()
        })
    {
        return panel
            .child(toolbar)
            .py_2()
            .text_color(colors::warning())
            .child(t!("audio_invalid_pcm"))
            .into_any_element();
    }

    let duration_ms = analysis.samples_per_channel as f64 * 1000. / analysis.sample_rate as f64;
    let focus = tab.audio_focus;
    let show_spectrum = !comparing && focus.plot == AudioPlot::Spectrum;
    let primary = services.engine.read(cx).engine.secondary_tab().is_none();
    let index = channel_index(services, tab, analysis, cx);
    let toolbar = if comparing
        && primary
        && tab.analysis_view == AnalysisView::Timing
        && analysis.channels.len() > 1
    {
        toolbar.child(channel_picker(services, tab, analysis, index))
    } else {
        toolbar
    };
    let panel = panel.child(toolbar.child(t!("audio_details", duration = duration_ms : {:.2}, rate = analysis.sample_rate, channels = analysis.channels.len(), samples = analysis.samples_per_channel).into_owned()));
    let panel = panel.when(!analysis.gaps.is_empty(), |p| {
        let missing: usize = analysis.gaps.iter().map(|g| g.len()).sum();
        let range = &analysis.spectrum_samples;
        p.child(
            div().text_color(colors::warning()).child(
                t!(
                    "audio_partial",
                    missing = missing,
                    first = range.start,
                    last = range.end.saturating_sub(1)
                )
                .into_owned(),
            ),
        )
    });
    if show_spectrum
        && analysis.channels.iter().any(|ch| {
            let spectrum = &ch.spectrum;
            !spectrum.bin_hz.is_finite()
                || spectrum.bin_hz <= 0.
                || spectrum.magnitudes.len() < 2
                || spectrum.bin_hz != analysis.channels[0].spectrum.bin_hz
                || spectrum.magnitudes.len() != analysis.channels[0].spectrum.magnitudes.len()
                || spectrum
                    .magnitudes
                    .iter()
                    .any(|m| !m.is_finite() || *m < 0.)
        })
    {
        return panel.child(t!("audio_no_spectrum")).into_any_element();
    }

    let spectrum = &analysis.channels[0].spectrum;
    let fixed = focus.bin.filter(|&i| i < spectrum.magnitudes.len());
    let bin = fixed.or_else(|| {
        show_spectrum
            .then(|| super::spectrum::dominant(analysis))
            .flatten()
    });
    let interactive = !comparing && tab.analysis_view == AnalysisView::Audio;
    let n = analysis.samples_per_channel;
    let sample = focus
        .frame_sample(n)
        .filter(|_| interactive && !show_spectrum);
    let panel = if show_spectrum {
        panel.child(spectrum_control(services, spectrum, bin, fixed.is_some()))
    } else if interactive {
        let caption = sample.map_or_else(
            || t!("audio_click").into_owned(),
            |i| {
                let label = t!("audio_sample", sample = i, offset = i as f64 * 1000. / f64::from(analysis.sample_rate) : {:.6});
                if analysis.sample(0, i).is_some() {
                    label.into_owned()
                } else {
                    format!("{label} · {}", t!("inspector_audio_gap"))
                }
            },
        );
        panel.child(super::controls::probe_controls(
            services,
            AudioPlot::Waveform,
            sample,
            n,
            caption,
            t!("audio_sample_range", max_sample = n - 1).into_owned(),
        ))
    } else {
        panel
    };

    let probe = if show_spectrum {
        FrameProbe::Frequency(bin)
    } else {
        FrameProbe::Time(sample)
    };
    let plot = ChannelPlot {
        services,
        analysis,
        probe,
        interactive,
        reading: primary.then_some(index),
        meter_width: rems(if interactive { 10.5 } else { 9.5 }),
    };
    panel
        .flex_grow(1.)
        .children(
            analysis
                .channels
                .iter()
                .enumerate()
                .map(|(i, ch)| plot.row(i, ch, cx)),
        )
        .child(plot.axis(duration_ms))
        .into_any_element()
}

#[derive(Clone, Copy)]
enum FrameProbe {
    Time(Option<usize>),
    Frequency(Option<usize>),
}

struct ChannelPlot<'a> {
    services: &'a AppServices,
    analysis: &'a AudioAnalysis,
    probe: FrameProbe,
    interactive: bool,
    reading: Option<usize>,
    meter_width: gpui::Rems,
}

pub(super) fn channel_name(layout: &ChannelLayout, i: usize) -> String {
    match layout.speakers().get(i) {
        Some(Speaker::Mono) => t!("audio_mono").into_owned(),
        Some(Speaker::FrontLeft) => t!("audio_left").into_owned(),
        Some(Speaker::FrontRight) => t!("audio_right").into_owned(),
        Some(Speaker::DualMonoLeft) => t!("audio_program_a").into_owned(),
        Some(Speaker::DualMonoRight) => t!("audio_program_b").into_owned(),
        Some(Speaker::FrontCenter) => t!("audio_front_center").into_owned(),
        Some(Speaker::Lfe) => t!("audio_lfe").into_owned(),
        Some(Speaker::WideLeft) => t!("audio_wide_left").into_owned(),
        Some(Speaker::WideRight) => t!("audio_wide_right").into_owned(),
        Some(Speaker::SurroundDirectLeft) => t!("audio_surround_direct_left").into_owned(),
        Some(Speaker::SurroundDirectRight) => t!("audio_surround_direct_right").into_owned(),
        Some(Speaker::SurroundLeft) => t!("audio_surround_left").into_owned(),
        Some(Speaker::SurroundRight) => t!("audio_surround_right").into_owned(),
        Some(Speaker::TopSurroundLeft) => t!("audio_top_surround_left").into_owned(),
        Some(Speaker::TopSurroundRight) => t!("audio_top_surround_right").into_owned(),
        Some(Speaker::SideLeft) => t!("audio_side_left").into_owned(),
        Some(Speaker::SideRight) => t!("audio_side_right").into_owned(),
        Some(Speaker::BackLeft) => t!("audio_back_left").into_owned(),
        Some(Speaker::BackRight) => t!("audio_back_right").into_owned(),
        Some(Speaker::FrontLeftOfCenter) => t!("audio_front_left_of_center").into_owned(),
        Some(Speaker::FrontRightOfCenter) => t!("audio_front_right_of_center").into_owned(),
        Some(Speaker::TopCenter) => t!("audio_top_center").into_owned(),
        Some(Speaker::TopFrontLeft) => t!("audio_top_front_left").into_owned(),
        Some(Speaker::TopFrontCenter) => t!("audio_top_front_center").into_owned(),
        Some(Speaker::TopFrontRight) => t!("audio_top_front_right").into_owned(),
        Some(Speaker::TopBackLeft) => t!("audio_top_back_left").into_owned(),
        Some(Speaker::TopBackCenter) => t!("audio_top_back_center").into_owned(),
        Some(Speaker::TopBackRight) => t!("audio_top_back_right").into_owned(),
        Some(Speaker::Lfe2) => t!("audio_lfe2").into_owned(),
        Some(Speaker::TopSideLeft) => t!("audio_top_side_left").into_owned(),
        Some(Speaker::TopSideRight) => t!("audio_top_side_right").into_owned(),
        Some(Speaker::BottomFrontCenter) => t!("audio_bottom_front_center").into_owned(),
        Some(Speaker::BottomFrontLeft) => t!("audio_bottom_front_left").into_owned(),
        Some(Speaker::BottomFrontRight) => t!("audio_bottom_front_right").into_owned(),
        Some(Speaker::BackCenter) => t!("audio_back_center").into_owned(),
        Some(Speaker::Discrete(n)) => {
            t!("audio_channel_n", channel = u32::from(*n) + 1).into_owned()
        }
        None => t!("audio_channel_n", channel = i.saturating_add(1)).into_owned(),
    }
}

pub(super) fn layout_name(layout: &ChannelLayout) -> String {
    (0..layout.len())
        .map(|i| layout.label(i))
        .collect::<Vec<_>>()
        .join(" · ")
}

const SCALE_WIDTH: f32 = 2.75;

impl ChannelPlot<'_> {
    fn axis(&self, duration_ms: f64) -> gpui::Div {
        let axis = div().flex_none().flex().items_center();
        let caption = div().w(self.meter_width).flex_none().px_2();
        match self.probe {
            FrameProbe::Frequency(_) => axis
                .child(div().w(rems(SCALE_WIDTH)).flex_none().child("dBFS"))
                .child(frequency_axis(self.analysis.sample_rate as f32 * 0.5))
                .child(caption.child(t!("audio_hann"))),
            FrameProbe::Time(_) => axis
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .justify_between()
                        .child("0 ms")
                        .child(format!("{duration_ms:.2} ms")),
                )
                .child(caption.child(t!("audio_scale"))),
        }
    }

    fn row(&self, i: usize, ch: &ChannelAnalysis, cx: &App) -> gpui::Div {
        let label = channel_name(&self.analysis.layout, i);
        let color = if i.is_multiple_of(2) {
            colors::audio()
        } else {
            colors::config()
        };
        // Share excess height equally. Three lines hold the channel,
        // peak and RMS in both the timing preview and the full inspector.
        let row = div()
            .w_full()
            .min_h(rems(3.2))
            .flex_1()
            .flex()
            .bg(colors::bg_panel());
        let mono = cx.theme().mono_font_family.clone();
        let meter = |text| {
            crate::components::readout(("channel-meter", i), text)
                .w(self.meter_width)
                .flex_none()
                .px_2()
                .flex()
                .flex_col()
                .line_height(rems(1.))
                .justify_center()
                .bg(if self.reading == Some(i) {
                    colors::accent_dim()
                } else {
                    colors::bg_surface()
                })
        };
        let channel = div().text_color(color).child(self.analysis.layout.label(i));
        let header = div().flex().items_center().justify_between().child(channel);
        let value = |text| {
            div()
                .font_family(mono.clone())
                .text_color(colors::warning())
                .child(text)
        };
        match self.probe {
            FrameProbe::Time(sample) => {
                let peak = dbfs(ch.peak);
                let rms = dbfs(ch.rms);
                let amplitude = sample
                    .and_then(|n| self.analysis.sample(i, n))
                    .map(pcm_level);
                let reading = amplitude
                    .as_ref()
                    .zip(sample)
                    .map(|(level, n)| t!("audio_reading", sample = n, value = level).into_owned())
                    .unwrap_or_default();
                let text = t!(
                    "audio_level",
                    channel = label,
                    state = reading,
                    peak = peak,
                    rms = rms
                )
                .into_owned();
                let level = |label: Cow<'static, str>, db: String| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(label)
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_color(colors::text_primary())
                                .child(format!("{db} dBFS")),
                        )
                };
                row.child(waveform(
                    ch.samples.clone(),
                    self.analysis.gaps.clone(),
                    color,
                    i,
                    sample.filter(|&n| self.analysis.sample(i, n).is_some()),
                    self.interactive.then_some(self.services),
                ))
                .child(
                    meter(text)
                        .child(header.when_some(amplitude, |el, v| el.child(value(v))))
                        .child(level(t!("audio_peak"), peak))
                        .child(level("RMS".into(), rms)),
                )
            }
            FrameProbe::Frequency(bin) => {
                let peak = peak_frequency(&ch.spectrum);
                let frequency = peak.map_or_else(
                    || t!("audio_no_peak").into_owned(),
                    |hz| format!("{hz:.1} Hz"),
                );
                let amplitude = bin.map(|n| format!("{} dBFS", dbfs(ch.spectrum.magnitudes[n])));
                let reading = amplitude
                    .as_ref()
                    .zip(bin)
                    .map(|(level, n)| t!("audio_bin_reading", bin = n, level = level).into_owned())
                    .unwrap_or_default();
                let text = t!(
                    "audio_peak_reading",
                    channel = label,
                    state = reading,
                    level = frequency
                )
                .into_owned();
                row.child(
                    div()
                        .w(rems(SCALE_WIDTH))
                        .flex_none()
                        .line_height(rems(1.))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .child("0")
                        .child("−48")
                        .child("−96"),
                )
                .child(spectrum_trace(
                    self.services,
                    ch.spectrum.clone(),
                    peak,
                    color,
                    bin,
                    i,
                ))
                .child(
                    meter(text)
                        .child(header.when_some(amplitude, |el, v| el.child(value(v))))
                        .child(t!("audio_estimated"))
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_color(colors::text_primary())
                                .child(frequency),
                        ),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_names_follow_roles_instead_of_assuming_two_channels_are_stereo() {
        let channels = ChannelLayout::new([Speaker::DualMonoLeft, Speaker::DualMonoRight]);
        assert_eq!(layout_name(&channels), "M1 · M2");
        assert_ne!(
            channel_name(&channels, 0),
            channel_name(&ChannelLayout::stereo(), 0)
        );
        let unknown = ChannelLayout::discrete(2);
        assert_ne!(
            channel_name(&unknown, 1),
            channel_name(&ChannelLayout::stereo(), 1)
        );
        assert_eq!(
            layout_name(&ChannelLayout::surround_5_1()),
            "FL · FR · FC · LFE · SL · SR"
        );
    }

    #[test]
    fn dbfs_is_relative_to_full_scale_amplitude() {
        assert_eq!(dbfs(1.), "0.0");
        assert_eq!(dbfs(0.9999), "0.0");
        assert_eq!(dbfs(0.5), "-6.0");
        assert_eq!(dbfs(std::f32::consts::FRAC_1_SQRT_2), "-3.0");
        assert_eq!(dbfs(0.001), "-60.0");
        assert_eq!(dbfs(2.), "6.0");
        assert_eq!(dbfs(0.), "−∞");
        for invalid in [-1., f32::INFINITY, f32::NAN] {
            assert_eq!(dbfs(invalid), "—");
        }
    }
}
