use analyzer_app::{AppCommand, StageDataKind, SummaryRow, SummarySection};
use analyzer_core::EntityAnchor;
use analyzer_decode::AudioAnalysis;
use gpui::{
    AnyElement, App, Bounds, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    PathBuilder, StatefulInteractiveElement as _, Styled, Window, assets::IconName, canvas, div,
    fill, point, px, rems, size,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    theme::ActiveTheme as _,
};

use crate::{
    components::StatusBadge,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::{render_entity_diagnostics, render_summary_section, render_syntax_highlights},
    },
    slots::{StageShell, StageSlotContribution},
    theme::colors,
};

pub struct AudioStagePresenter;

fn dbfs(value: f32) -> String {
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

// Preserve transients when several decoded min/max bins occupy one column.
// Keep the signed range, including a DC offset, without normalizing each frame.
fn waveform_columns(
    bins: &[(f32, f32)],
    width: usize,
) -> impl ExactSizeIterator<Item = (f32, f32)> {
    let count = bins.len().min(width);
    (0..count).map(move |i| {
        let group = &bins[i * bins.len() / count..(i + 1) * bins.len() / count];
        group.iter().fold(
            (f32::INFINITY, f32::NEG_INFINITY),
            |(min, max), &(lo, hi)| (min.min(lo), max.max(hi)),
        )
    })
}

fn waveform(bins: Vec<(f32, f32)>, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if bins.is_empty() || w < 1. || h < 2. {
                return;
            }
            let mut rect = |x, y, width, height, color| {
                window.paint_quad(fill(
                    Bounds::new(
                        bounds.origin + point(px(x), px(y)),
                        size(px(width), px(height)),
                    ),
                    color,
                ));
            };
            for fraction in [0.25, 0.5, 0.75] {
                rect(w * fraction, 0., 1., h, colors::border());
            }
            rect(0., h * 0.5 - 0.5, w, 1., colors::border_bright());

            let columns = waveform_columns(&bins, w.floor() as usize);
            let step = w / columns.len() as f32;
            let y = |amplitude: f32| (1. - amplitude.clamp(-1., 1.)) * 0.5 * (h - 1.);
            // Connect bin centers so a zoomed-in trace stays continuous.
            let mut trace = PathBuilder::stroke(px(1.));
            for (i, (lo, hi)) in columns.enumerate() {
                let x = (i as f32 * step).round();
                let end = ((i + 1) as f32 * step).round().min(w);
                let center =
                    bounds.origin + point(px((x + end) * 0.5), px(y((lo + hi) * 0.5) + 0.5));
                if i == 0 {
                    trace.move_to(center);
                } else {
                    trace.line_to(center);
                }
                // Keep both signed extrema even when many samples share one pixel.
                rect(x, y(hi), end - x, y(lo) - y(hi) + 1., color);
            }
            if let Ok(path) = trace.build() {
                window.paint_path(path, color);
            }
        },
    )
    .h_full()
    .flex_1()
    .min_w_0()
}

fn render_pcm(result: Option<Result<&AudioAnalysis, &str>>, cx: &App) -> AnyElement {
    let panel = div()
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs()
        .text_color(colors::text_secondary());
    let analysis = match result {
        None => return panel.py_2().child("Decoding audio…").into_any_element(),
        Some(Err(reason)) => {
            return panel
                .py_2()
                .child(
                    div()
                        .text_color(colors::warn_amber())
                        .child("PCM unavailable"),
                )
                .child(reason.to_owned())
                .into_any_element();
        }
        Some(Ok(analysis)) => analysis,
    };
    if analysis.sample_rate == 0
        || analysis.samples_per_channel == 0
        || analysis.channels.is_empty()
        || analysis.channels.iter().any(|ch| {
            ch.waveform.is_empty()
                || ch
                    .waveform
                    .iter()
                    .any(|&(lo, hi)| !lo.is_finite() || !hi.is_finite() || lo > hi)
        })
    {
        return panel
            .py_2()
            .text_color(colors::warn_amber())
            .child("PCM unavailable · Decoder returned invalid or empty samples")
            .into_any_element();
    }

    let duration_ms = analysis.samples_per_channel as f64 * 1000. / analysis.sample_rate as f64;
    let meter_width = rems(7.5);
    let mono = cx.theme().mono_font_family.clone();
    let level = |label: &'static str, value| {
        div()
            .flex()
            .items_center()
            .justify_between()
            .child(label)
            .child(
                div()
                    .font_family(mono.clone())
                    .text_color(colors::text_primary())
                    .child(dbfs(value)),
            )
    };
    panel
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors::text_primary())
                        .child("PCM waveform"),
                )
                .child(format!(
                    "{} Hz · {} ch · {} samples/ch",
                    analysis.sample_rate,
                    analysis.channels.len(),
                    analysis.samples_per_channel,
                )),
        )
        .children(analysis.channels.iter().enumerate().map(|(i, ch)| {
            let label = match (analysis.channels.len(), i) {
                (1, _) => "Mono".to_owned(),
                (2, 0) => "Left".to_owned(),
                (2, 1) => "Right".to_owned(),
                _ => format!("CH {}", i + 1),
            };
            let color = if i % 2 == 0 {
                colors::audio_emerald()
            } else {
                colors::config_cyan()
            };
            div()
                .w_full()
                .h(px(if analysis.channels.len() == 1 {
                    124.
                } else {
                    60.
                }))
                .flex_none()
                .flex()
                .bg(colors::bg_panel())
                .child(waveform(ch.waveform.clone(), color))
                .child(
                    div()
                        .w(meter_width)
                        .flex_none()
                        .px_2()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .bg(colors::bg_surface())
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .child(div().text_color(color).child(label))
                                .child("dBFS"),
                        )
                        .child(level("Peak", ch.peak))
                        .child(level("RMS", ch.rms)),
                )
        }))
        .child(
            div()
                .flex()
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .justify_between()
                        .child("0 ms")
                        .child(format!("{duration_ms:.2} ms")),
                )
                .child(
                    div()
                        .w(meter_width)
                        .flex_none()
                        .px_2()
                        .child("±1 full scale"),
                ),
        )
        .into_any_element()
}

impl StagePresenter for AudioStagePresenter {
    fn key(&self) -> &'static str {
        "audio"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Audio {
            frame_id,
            params,
            av_offset_ms,
        } = ctx.stage
        else {
            return div().into_any_element();
        };

        let av_txt = av_offset_ms
            .map(|d| format!("{d:+} ms vs nearest video"))
            .unwrap_or_else(|| "No video track".to_owned());

        let (track_id, spec_section) = {
            let store = ctx.services.engine.read(cx);
            let tab = store.active_tab();
            let frame = tab.session.frame(*frame_id);
            let pkt_count = tab.session.packets_of(*frame_id).len();
            let track_id = frame.map(|f| f.track_id);
            let byte_range = frame
                .map(|f| format!("0x{:x}..0x{:x}", f.byte_range.start, f.byte_range.end))
                .unwrap_or_else(|| "—".to_owned());
            let sec = SummarySection {
                title: format!("Audio Frame Spec · #{}", frame_id.0),
                rows: vec![
                    SummaryRow {
                        key: "Codec".to_owned(),
                        value: params.codec.clone(),
                    },
                    SummaryRow {
                        key: "Track sample rate".to_owned(),
                        value: params
                            .sample_rate
                            .map(|r| format!("{r} Hz"))
                            .unwrap_or_else(|| "—".to_owned()),
                    },
                    SummaryRow {
                        key: "Track channels".to_owned(),
                        value: params
                            .channels
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "—".to_owned()),
                    },
                    SummaryRow {
                        key: "Indexed duration".to_owned(),
                        value: params
                            .duration_ms
                            .map(|d| format!("{d} ms"))
                            .unwrap_or_else(|| "—".to_owned()),
                    },
                    SummaryRow {
                        key: "DTS / PTS".to_owned(),
                        value: format!("{} / {} ms", params.dts_ms, params.pts_ms),
                    },
                    SummaryRow {
                        key: "A/V Offset".to_owned(),
                        value: av_txt,
                    },
                    SummaryRow {
                        key: "Approx Bitrate".to_owned(),
                        value: params
                            .approx_kbps
                            .map(|k| format!("{k} kbps"))
                            .unwrap_or_else(|| "—".to_owned()),
                    },
                    SummaryRow {
                        key: "Byte Range".to_owned(),
                        value: format!("{byte_range} ({} B)", params.byte_len),
                    },
                    SummaryRow {
                        key: "Track / Pkts".to_owned(),
                        value: format!(
                            "T#{} · {} pkts",
                            track_id.map(|t| t.0).unwrap_or(0),
                            pkt_count
                        ),
                    },
                ],
            };
            (track_id, sec)
        };

        let mut body = div()
            .id(("audio-stage-scroll", frame_id.0 as usize))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .child(render_pcm(
                ctx.services.engine.read(cx).active_audio_analysis(),
                cx,
            ));

        if let Some(diag) = render_entity_diagnostics(ctx.services, cx) {
            body = body.child(diag);
        }

        body = body.child(render_summary_section(&spec_section, cx));

        if let Some(highlights) = render_syntax_highlights(ctx.services, cx) {
            body = body.child(highlights);
        }

        let mut shell = StageShell::new(body)
            .header_left(StatusBadge::new("AUDIO").audio())
            .header_left(
                div()
                    .text_xs()
                    .text_color(colors::text_primary())
                    .child(format!("Frame #{} · {}", frame_id.0, params.codec)),
            )
            .header_right(
                div()
                    .text_xs()
                    .text_color(colors::text_secondary())
                    .child(format!("PTS {}ms · {} B", params.pts_ms, params.byte_len)),
            );

        if let Some(tid) = track_id {
            let svc_cfg = ctx.services.clone();
            shell = shell.header_right(
                Button::new("aud-track-cfg")
                    .icon(IconName::FileCode)
                    .label("Track Config")
                    .xsmall()
                    .ghost()
                    .on_click(move |_ev, window, cx| {
                        svc_cfg.dispatch(
                            AppCommand::SelectAnchor(EntityAnchor::TrackConfig(tid)),
                            Some(window),
                            cx,
                        );
                    }),
            );
        }

        shell.with_contributions(contributions).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn narrow_waveforms_preserve_signed_extrema_and_single_bin_transients() {
        let bins = [
            (0.1, 0.2),
            (0.2, 1.),
            (-0.9, -0.5),
            (-0.5, -0.2),
            (-0.4, -0.1),
        ];
        assert_eq!(
            waveform_columns(&bins, 2).collect::<Vec<_>>(),
            [(0.1, 1.), (-0.9, -0.1)]
        );
        assert_eq!(waveform_columns(&bins, 1).next(), Some((-0.9, 1.)));
        assert_eq!(waveform_columns(&bins, 800).collect::<Vec<_>>(), bins);
        assert_eq!(waveform_columns(&[(0., 0.)], 5).next(), Some((0., 0.)));
        assert!(waveform_columns(&bins, 0).next().is_none());
        assert!(waveform_columns(&[], 800).next().is_none());
    }
}
