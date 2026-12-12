use analyzer_app::{AppCommand, StageDataKind, SummaryRow, SummarySection};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_decode::Spectrum;
use gpui::{
    AnyElement, App, Bounds, Context, ElementId, Hsla, InteractiveElement, IntoElement,
    ParentElement, PathBuilder, StatefulInteractiveElement as _, Styled, TextAlign, Window,
    assets::IconName, canvas, div, fill, point, prelude::FluentBuilder as _, px, rems, size,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    theme::ActiveTheme as _,
};

use crate::{
    components::StatusBadge,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::{render_entity_diagnostics, render_summary_section, render_syntax_highlights},
    },
    slots::{StageShell, StageSlotContribution},
    stores::{AppServices, AudioContextStore, ListenChannel, PlaybackStatus},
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

const SPECTRUM_FLOOR_DB: f32 = -96.;

// A logarithmic scale with a 100 Hz offset keeps DC visible and leaves room
// to compare low notes without letting the first FFT bin dominate the plot.
fn frequency_position(hz: f32, nyquist: f32) -> f32 {
    (hz / 100.).ln_1p() / (nyquist / 100.).ln_1p()
}

fn spectrum_y(magnitude: f32) -> f32 {
    (20. * magnitude.log10() / SPECTRUM_FLOOR_DB).clamp(0., 1.)
}

fn frequency_ticks(
    nyquist: f32,
    width: f32,
    rem: f32,
) -> impl Iterator<Item = (f32, &'static str)> {
    let mut previous = 0.;
    [
        (100., "100"),
        (200., "200"),
        (500., "500"),
        (1000., "1k"),
        (2000., "2k"),
        (5000., "5k"),
        (10000., "10k"),
        (20000., "20k"),
    ]
    .into_iter()
    .filter_map(move |(hz, label)| {
        let x = frequency_position(hz, nyquist) * width;
        if x - previous < 2.6 * rem || width - x < 4.5 * rem {
            return None;
        }
        previous = x;
        Some((x, label))
    })
}

fn frequency_axis(nyquist: f32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let w = f32::from(bounds.size.width);
            let rem = f32::from(window.rem_size());
            let style = window.text_style();
            let mut label = |x, align: f32, text: &str| {
                let line = window.text_system().shape_line(
                    text.to_owned().into(),
                    px(rem * 0.75),
                    &[style.to_run(text.len())],
                    None,
                );
                let origin = bounds.origin + point(px(x) - line.width() * align, px(0.));
                let _ = line.paint(
                    origin,
                    bounds.size.height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            };
            if w >= 6. * rem {
                label(0., 0., "0 Hz");
            }
            for (x, text) in frequency_ticks(nyquist, w, rem) {
                label(x, 0.5, text);
            }
            if w >= 4. * rem {
                label(w, 1., &format!("{nyquist:.0} Hz"));
            }
        },
    )
    .flex_1()
    .min_w_0()
    .h(rems(1.1))
}

// Keep the loudest bin per screen column, including narrow high-frequency
// peaks that would be lost by taking every nth sample on a logarithmic scale.
fn spectrum_columns(spectrum: &Spectrum, width: usize) -> Vec<(usize, f32)> {
    let bins = &spectrum.magnitudes;
    if width == 0 || bins.len() < 2 {
        return Vec::new();
    }
    let nyquist = spectrum.bin_hz * (bins.len() - 1) as f32;
    let mut columns: Vec<(usize, f32)> = Vec::with_capacity(width.min(bins.len()));
    for (i, &mag) in bins.iter().enumerate() {
        let x = (frequency_position(i as f32 * spectrum.bin_hz, nyquist) * (width - 1) as f32)
            .round() as usize;
        if let Some((prev_x, prev_mag)) = columns.last_mut()
            && *prev_x == x
        {
            *prev_mag = prev_mag.max(mag);
        } else {
            columns.push((x, mag));
        }
    }
    columns
}

fn peak_frequency(spectrum: &Spectrum) -> Option<f32> {
    let nyquist = spectrum.bin_hz * spectrum.magnitudes.len().saturating_sub(1) as f32;
    spectrum
        .peak_hz
        .filter(|&hz| hz.is_finite() && hz > 0. && hz <= nyquist)
}

fn spectrum_trace(spectrum: Spectrum, peak: Option<f32>, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            let rem = f32::from(window.rem_size());
            if w < 2. || h <= rem {
                return;
            }
            let nyquist = spectrum.bin_hz * (spectrum.magnitudes.len() - 1) as f32;
            let origin = bounds.origin + point(px(0.), px(rem * 0.5));
            let h = h - rem;
            for (x, _) in frequency_ticks(nyquist, w, rem) {
                window.paint_quad(fill(
                    Bounds::new(origin + point(px(x), px(0.)), size(px(1.), px(h))),
                    colors::border(),
                ));
            }
            for fraction in [0., 0.5, 1.] {
                window.paint_quad(fill(
                    Bounds::new(
                        origin + point(px(0.), px(h * fraction)),
                        size(px(w), px(1.)),
                    ),
                    colors::border_bright(),
                ));
            }
            let mut trace = PathBuilder::stroke(px(1.5));
            let mut area = PathBuilder::fill();
            area.move_to(origin + point(px(0.), px(h)));
            for (x, magnitude) in spectrum_columns(&spectrum, w as usize) {
                let pos = origin + point(px(x as f32), px(h * spectrum_y(magnitude)));
                if x == 0 {
                    trace.move_to(pos);
                } else {
                    trace.line_to(pos);
                }
                area.line_to(pos);
            }
            area.line_to(origin + point(px(w - 1.), px(h)));
            area.close();
            if let Ok(path) = area.build() {
                window.paint_path(path, color.opacity(0.2));
            }
            if let Ok(path) = trace.build() {
                window.paint_path(path, color);
            }
            if let Some(hz) = peak {
                let x = frequency_position(hz, nyquist) * (w - 1.);
                window.paint_quad(fill(
                    Bounds::new(origin + point(px(x), px(0.)), size(px(1.), px(h))),
                    color.opacity(0.7),
                ));
            }
        },
    )
    .h_full()
    .flex_1()
    .min_w_0()
}

fn segment(button: Button, selected: bool) -> Button {
    let button = button.selected(selected);
    if selected {
        button.primary()
    } else {
        button.outline()
    }
}

fn view_selector(services: &AppServices, show_spectrum: bool) -> impl IntoElement {
    let button = |label: &'static str, spectrum, tooltip: &'static str| {
        let viewport = services.viewport.clone();
        let selected = spectrum == show_spectrum;
        let button = Button::new(label)
            .label(label)
            .tooltip(tooltip)
            .on_click(move |_, _, cx| {
                viewport.update(cx, |vp, cx| {
                    vp.show_audio_spectrum = spectrum;
                    cx.notify();
                });
            });
        segment(button, selected)
    };
    ButtonGroup::new("audio-view")
        .xsmall()
        .child(button("Waveform", false, "Decoded PCM samples and levels"))
        .child(button(
            "Spectrum",
            true,
            "Hann-windowed spectrum · Frequency resolution depends on frame duration",
        ))
}

fn scope_selector(services: &AppServices, enabled: bool) -> impl IntoElement + use<> {
    let option = |label: &'static str, context: bool, tooltip: &'static str| {
        let state = services.audio_context.clone();
        let button =
            Button::new(label)
                .label(label)
                .tooltip(tooltip)
                .on_click(move |_, window, cx| {
                    state.update(cx, |state, cx| state.set_mode(context, cx));
                    if context {
                        window.focus(&state.read(cx).focus.clone(), cx);
                    }
                });
        segment(button, enabled == context)
    };
    ButtonGroup::new("audio-scope")
        .xsmall()
        .child(option("Frame", false, "Inspect one decoded audio frame"))
        .child(option(
            "Context",
            true,
            "View and play the waveform and spectrogram across nearby frames",
        ))
}

// A click on a GPUI button can leave the previous text input focused. Keep
// Space local to the audio panel, including after a toolbar operation.
fn context_button(
    services: &AppServices,
    id: impl Into<ElementId>,
    action: impl Fn(&mut AudioContextStore, &mut Context<AudioContextStore>) + 'static,
) -> Button {
    let audio = services.audio_context.clone();
    Button::new(id).xsmall().on_click(move |_, window, cx| {
        window.focus(&audio.read(cx).focus.clone(), cx);
        audio.update(cx, &action);
    })
}

fn playback_controls(
    services: &AppServices,
    context: &AudioContextStore,
    stereo: bool,
    playable: bool,
    selected: bool,
) -> impl IntoElement + use<> {
    let status = context.playback_status();
    let (label, icon, tip) = match status {
        Some(PlaybackStatus::Opening) => ("Opening…", IconName::Play, "Opening audio output"),
        Some(PlaybackStatus::Playing(_)) => ("Pause", IconName::Pause, "Pause playback · Space"),
        Some(PlaybackStatus::Paused(_)) => ("Resume", IconName::Play, "Resume playback · Space"),
        _ if selected => ("Play", IconName::Play, "Play the selection · Space"),
        _ => ("Play", IconName::Play, "Play the visible window · Space"),
    };
    let play = context_button(services, "audio-play", |state, cx| {
        state.toggle_playback(cx);
    })
    .icon(icon)
    .label(label)
    .tooltip(tip)
    .primary()
    .w(rems(5.5))
    .disabled(!playable || matches!(status, Some(PlaybackStatus::Opening)));
    let stop = context_button(services, "audio-stop", AudioContextStore::stop)
        .icon(IconName::Square)
        .label("Stop")
        .tooltip("Stop and return to the start of the range")
        .outline()
        .disabled(status.is_none());
    let repeat = context_button(services, "audio-loop", AudioContextStore::toggle_repeat)
        .label("Loop")
        .toggled(context.repeat)
        .tooltip("Repeat the selection or visible window");
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(play)
        .child(stop)
        .child(segment(repeat, context.repeat))
        .when(stereo, |row| {
            let channel = |mode, label: &'static str, tip: &'static str| {
                let button = context_button(
                    services,
                    ("audio-listen", mode as usize),
                    move |state, cx| {
                        state.listen(mode, cx);
                    },
                )
                .label(label)
                .tooltip(tip);
                segment(button, context.channel == mode)
            };
            row.child(
                ButtonGroup::new("listen-channel")
                    .xsmall()
                    .child(channel(
                        ListenChannel::Both,
                        "Stereo",
                        "Listen to both channels",
                    ))
                    .child(channel(
                        ListenChannel::Left,
                        "L",
                        "Listen to the left channel in both ears",
                    ))
                    .child(channel(
                        ListenChannel::Right,
                        "R",
                        "Listen to the right channel in both ears",
                    )),
            )
        })
}

fn render_audio(services: &AppServices, frame: FrameId, cx: &App) -> AnyElement {
    let context = services.audio_context.read(cx);
    let mut toolbar = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(scope_selector(services, context.enabled));
    let panel = div()
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs()
        .text_color(colors::text_secondary());
    if !context.enabled {
        return render_pcm(services, panel, toolbar, cx);
    }
    let audio = services.audio_context.clone();
    let panel = panel
        .track_focus(&context.focus)
        .on_key_down(move |ev, window, cx| {
            if ev.keystroke.key == "space"
                && !ev.keystroke.modifiers.modified()
                && !ev.is_held
                && !ev.prefer_character_input
                && audio.read(cx).focus.is_focused(window)
                && !window.has_active_dialog(cx)
                && !window.has_focused_input(cx)
                && audio.update(cx, AudioContextStore::toggle_playback)
            {
                cx.stop_propagation();
            }
        });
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

    let mut durations = ButtonGroup::new("audio-window").xsmall();
    for secs in [1, 5, 10, 30] {
        let button = context_button(
            services,
            ("audio-duration", secs as usize),
            move |state, cx| {
                state.set_duration(secs, cx);
            },
        )
        .label(format!("{secs}s"))
        .tooltip("Show nearby audio around the selected frame");
        durations = durations.child(segment(button, context.seconds == secs));
    }
    toolbar = toolbar.child(durations);
    if context.appended {
        toolbar = toolbar.child(
            context_button(services, "refresh-context", |state, cx| {
                state.set_duration(state.seconds, cx)
            })
            .label("Refresh")
            .tooltip("Include newer live audio in this window")
            .ghost(),
        );
    }
    let Some(plot) = &context.plot else {
        let message = if let Some(reason) = &context.error {
            div().text_color(colors::warn_amber()).child(reason.clone())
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
            row.child(
                div()
                    .text_color(colors::warn_amber())
                    .child("Gaps play and export as silence"),
            )
        })
        .when(data.skipped > 0, |row| {
            row.child(
                div()
                    .text_color(colors::warn_amber())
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
    } else {
        "Click to locate a frame · Drag to select · Space to play or pause".to_owned()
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
        ))
        .child(div().flex_1())
        .child(
            context_button(services, "context-zoom", |state, cx| state.zoom(false, cx))
                .label("Zoom")
                .tooltip("Zoom to selection")
                .outline()
                .disabled(!selected),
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
            panel.child(
                div()
                    .text_color(colors::warn_amber())
                    .child(message.clone()),
            )
        })
        .child(super::audio_context::render_charts(
            services,
            data.clone(),
            plot.image.clone(),
            frame,
            plot.visible.clone(),
            plot.selection.clone(),
        ))
        .into_any_element()
}

fn render_pcm(
    services: &AppServices,
    panel: gpui::Div,
    toolbar: gpui::Div,
    cx: &App,
) -> AnyElement {
    let result = services.engine.read(cx).active_audio_analysis();
    let analysis = match result {
        None => {
            return panel
                .child(toolbar)
                .child("Decoding audio…")
                .into_any_element();
        }
        Some(Err(reason)) => {
            return panel
                .child(toolbar)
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
            .child(toolbar)
            .py_2()
            .text_color(colors::warn_amber())
            .child("PCM unavailable · Decoder returned invalid or empty samples")
            .into_any_element();
    }

    let duration_ms = analysis.samples_per_channel as f64 * 1000. / analysis.sample_rate as f64;
    let show_spectrum = services.viewport.read(cx).show_audio_spectrum;
    let panel = panel.child(
        toolbar
            .child(view_selector(services, show_spectrum))
            .child(format!(
                "{} Hz · {} ch · {} samples/ch · {duration_ms:.2} ms",
                analysis.sample_rate,
                analysis.channels.len(),
                analysis.samples_per_channel,
            )),
    );
    if show_spectrum
        && analysis.channels.iter().any(|ch| {
            let spectrum = &ch.spectrum;
            !spectrum.bin_hz.is_finite()
                || spectrum.bin_hz <= 0.
                || spectrum.magnitudes.len() < 2
                || spectrum
                    .magnitudes
                    .iter()
                    .any(|m| !m.is_finite() || *m < 0.)
        })
    {
        return panel
            .child("Spectrum unavailable for this frame")
            .into_any_element();
    }

    let scale_width = rems(2.75);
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
    let axis = div().flex().items_center();
    let caption = div().w(meter_width).flex_none().px_2();
    let axis = if show_spectrum {
        axis.child(div().w(scale_width).flex_none().child("dBFS"))
            .child(frequency_axis(analysis.sample_rate as f32 * 0.5))
            .child(caption.child("Hann window"))
    } else {
        axis.child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .justify_between()
                .child("0 ms")
                .child(format!("{duration_ms:.2} ms")),
        )
        .child(caption.child("±1 full scale"))
    };
    panel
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
            let row = div()
                .w_full()
                .h(px(if analysis.channels.len() == 1 {
                    124.
                } else {
                    60.
                }))
                .flex_none()
                .flex()
                .bg(colors::bg_panel());
            let meter = div()
                .w(meter_width)
                .flex_none()
                .px_2()
                .flex()
                .flex_col()
                .justify_center()
                .bg(colors::bg_surface());
            let channel = div().text_color(color).child(label);
            if show_spectrum {
                let peak = peak_frequency(&ch.spectrum);
                return row
                    .child(
                        div()
                            .w(scale_width)
                            .flex_none()
                            .flex()
                            .flex_col()
                            .justify_between()
                            .child("0")
                            .child("−48")
                            .child("−96"),
                    )
                    .child(spectrum_trace(ch.spectrum.clone(), peak, color))
                    .child(
                        meter.child(channel).child("Peak frequency").child(
                            div()
                                .font_family(mono.clone())
                                .text_color(colors::text_primary())
                                .child(peak.map_or_else(
                                    || "No peak".to_owned(),
                                    |hz| format!("{hz:.1} Hz"),
                                )),
                        ),
                    );
            }
            row.child(waveform(ch.waveform.clone(), color)).child(
                meter
                    .child(div().flex().justify_between().child(channel).child("dBFS"))
                    .child(level("Peak", ch.peak))
                    .child(level("RMS", ch.rms)),
            )
        }))
        .child(axis)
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

        let scroll_id = if ctx.services.audio_context.read(cx).enabled {
            (
                "audio-context-scroll",
                ctx.services.engine.read(cx).active_tab().id.0 as usize,
            )
        } else {
            ("audio-stage-scroll", frame_id.0 as usize)
        };
        let mut body = div()
            .id(scroll_id)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .child(render_audio(ctx.services, *frame_id, cx));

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
    fn spectrum_axes_span_dc_through_nyquist_and_use_a_fixed_dbfs_scale() {
        let nyquist = 24_000.;
        assert_eq!(frequency_position(0., nyquist), 0.);
        assert_eq!(frequency_position(nyquist, nyquist), 1.);
        let octave = |hz| frequency_position(hz * 2., nyquist) - frequency_position(hz, nyquist);
        assert!(octave(220.) > 0.08 && octave(440.) > 0.08);
        assert_eq!(spectrum_y(1.), 0.);
        assert_eq!(spectrum_y(2.), 0.);
        assert!((spectrum_y(10_f32.powf(-48. / 20.)) - 0.5).abs() < 1e-5);
        assert_eq!(spectrum_y(0.), 1.);
        assert_eq!(spectrum_y(1e-8), 1.);
    }

    #[test]
    fn frequency_labels_leave_space_for_the_endpoints_when_resized() {
        let ticks = frequency_ticks(22_050., 690., 16.).collect::<Vec<_>>();
        assert!(ticks.iter().any(|&(_, label)| label == "100"));
        assert!(ticks.iter().any(|&(_, label)| label == "1k"));
        assert!(ticks.iter().any(|&(_, label)| label == "10k"));
        assert!(ticks.windows(2).all(|p| p[1].0 - p[0].0 > 40.));
        assert!(ticks.last().unwrap().0 < 690. - 70.);
        assert!(frequency_ticks(4_000., 100., 16.).next().is_none());
    }

    #[test]
    fn narrow_spectra_keep_high_frequency_peaks_without_guessing_a_tone() {
        let mut spectrum = Spectrum {
            bin_hz: 46.875,
            magnitudes: vec![0.; 513],
            peak_hz: None,
        };
        assert_eq!(peak_frequency(&spectrum), None);
        spectrum.magnitudes[0] = 0.25;
        assert_eq!(peak_frequency(&spectrum), None);
        spectrum.magnitudes[511] = 0.8;
        spectrum.peak_hz = Some(511. * spectrum.bin_hz);
        assert_eq!(peak_frequency(&spectrum), spectrum.peak_hz);
        let columns = spectrum_columns(&spectrum, 40);
        assert_eq!(columns.first(), Some(&(0, 0.25)));
        assert_eq!(columns.last(), Some(&(39, 0.8)));
        assert!(columns.windows(2).all(|p| p[0].0 < p[1].0));
        assert!(spectrum_columns(&spectrum, 0).is_empty());
        for invalid in [0., -1., f32::NAN, 24_001.] {
            spectrum.peak_hz = Some(invalid);
            assert_eq!(peak_frequency(&spectrum), None);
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
