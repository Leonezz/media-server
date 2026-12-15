//! Coordination of the selected frame with its bounded audio context.
use super::controls::{context_button, playback_controls, scope_selector};
use super::frame::render_pcm;
use super::*;

pub(super) fn render_audio(services: &AppServices, frame: FrameId, cx: &App) -> AnyElement {
    let context = services.audio_context.read(cx);
    let store = services.engine.read(cx);
    let full = store.active_tab().analysis_view == AnalysisView::Audio;
    let focus = store.active_tab().audio_focus;
    let mut toolbar = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .when(full, |bar| bar.child(scope_selector(services, focus.scope)))
        .when(!full, |bar| {
            let svc = services.clone();
            bar.child(
                Button::new("open-audio-analysis")
                    .xsmall()
                    .outline()
                    .label("Open audio & playback")
                    .icon(IconName::AudioLines)
                    .on_click(move |_, window, cx| {
                        svc.dispatch(
                            AppCommand::SetAnalysisView(AnalysisView::Audio),
                            Some(window),
                            cx,
                        );
                    }),
            )
        });
    let panel = div()
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs()
        .text_color(colors::text_secondary());
    if !full || focus.scope == AudioScope::Frame {
        return render_pcm(services, panel, toolbar, cx);
    }
    let panel = panel.track_focus(&context.focus);
    if context.needs_pin(cx) {
        let services = services.clone();
        return panel
            .child(
                toolbar
                    .child(
                        Button::new("pin-live-audio")
                            .label("Pin frame")
                            .tooltip(
                                "Turn off Follow to inspect this window while capture continues",
                            )
                            .xsmall()
                            .outline()
                            .on_click(move |_, window, cx| {
                                services.dispatch(
                                    AppCommand::SetLiveFollow(false),
                                    Some(window),
                                    cx,
                                );
                            }),
                    )
                    .child("Pin a frame to inspect live audio. Capture will continue."),
            )
            .into_any_element();
    }

    let svc = services.clone();
    toolbar = toolbar.child(segmented(
        "audio-window",
        "Window length",
        focus.seconds,
        &[("1s", 1), ("5s", 5), ("10s", 10), ("30s", 30)],
        move |seconds, w, cx| {
            svc.dispatch(AppCommand::SetAudioWindow(seconds), Some(w), cx);
            w.focus(&svc.audio_context.read(cx).focus.clone(), cx);
        },
    ));
    if context.appended {
        toolbar = toolbar.child(
            context_button(services, "refresh-context", |state, cx| state.refresh(cx))
                .label("Refresh")
                .tooltip("Include newer live audio in this window")
                .ghost(),
        );
    }
    let Some(plot) = &context.plot else {
        let message = if let Some(reason) = &context.error {
            div().text_color(colors::warning()).child(reason.clone())
        } else {
            div().child("Decoding nearby audio and computing spectrogram…")
        };
        return panel
            .child(toolbar)
            .child(message.py_2())
            .into_any_element();
    };

    let data = &plot.data;
    let range = plot.range();
    let rate = f64::from(data.pcm.sample_rate);
    let covered = plot.covered_samples();
    let gaps = covered < range.len();
    let zoomed = plot.visible != (0..data.samples());
    let selected = plot.selection.is_some();
    let caption = if selected {
        "Selection"
    } else if zoomed {
        "Zoom"
    } else {
        "Window"
    };
    let duration = range.len() as f64 * 1000. / rate;
    let elapsed = context
        .playhead()
        .map(|pos| pos.saturating_sub(range.start) as f64 * 1000. / rate);
    let duration = if duration >= 1000. {
        let prefix = elapsed.map_or_else(String::new, |ms| format!("{:.3} / ", ms / 1000.));
        format!("{prefix}{:.3} s", duration / 1000.)
    } else {
        let prefix = elapsed.map_or_else(String::new, |ms| format!("{ms:.2} / "));
        format!("{prefix}{duration:.2} ms")
    };
    toolbar = toolbar
        .child(format!("{caption} · {duration}"))
        .when(gaps, |row| {
            row.child(div().text_color(colors::warning()).child(if covered == 0 {
                "Gap · no decoded samples, measurement or playback"
            } else {
                "Gaps are filled with silence in preview and WAV"
            }))
        })
        .when(data.skipped > 0, |row| {
            row.child(
                div()
                    .text_color(colors::warning())
                    .child(format!("{} skipped", data.skipped)),
            )
        });
    let hint = if selected {
        let ms = |n: usize| data.start_us as f64 / 1000. + n as f64 * 1000. / rate;
        format!(
            "{:.2} – {:.2} ms · {} samples/ch",
            ms(range.start),
            ms(range.end),
            range.len()
        )
    } else if store.single_keys {
        "Click to locate a frame · Drag to select · Space to play or pause".to_owned()
    } else {
        "Click to locate a frame · Drag to select".to_owned()
    };
    let actions = div()
        .flex()
        .flex_none()
        .items_center()
        .flex_wrap()
        .gap_1()
        .child(playback_controls(
            services,
            context,
            data.pcm.channels == 2,
            covered > 0,
            selected,
            store.single_keys,
        ))
        .child(div().flex_1())
        .child(
            context_button(services, "context-zoom", |state, cx| state.zoom(false, cx))
                .label("Zoom")
                .tooltip("Zoom to selection")
                .outline()
                .disabled(!selected || covered == 0),
        )
        .child(
            context_button(services, "context-fit", |state, cx| state.zoom(true, cx))
                .label("Reset")
                .tooltip("Show the full window and clear selection")
                .ghost()
                .disabled(!selected && !zoomed),
        )
        .child(
            context_button(services, "context-export", |state, cx| state.save_wave(cx))
                .label(if selected {
                    "Export selection (WAV)"
                } else {
                    "Export window (WAV)"
                })
                .tooltip("Save all channels as 32-bit float WAV · Gaps are filled with silence")
                .outline()
                .disabled(covered == 0),
        );
    panel
        .max_h_full()
        .min_h(px(300.))
        .child(
            toolbar
                .flex_none()
                .child(div().flex_1().min_w_0().truncate().text_right().child(hint)),
        )
        .child(actions)
        .when_some(context.playback_error.as_ref(), |panel, message| {
            panel.child(div().text_color(colors::warning()).child(message.clone()))
        })
        .child(context::render_charts(
            services,
            data.clone(),
            plot.image.clone(),
            frame,
            plot.visible.clone(),
            plot.selection.clone(),
        ))
        .into_any_element()
}
