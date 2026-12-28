//! The selected access unit and the playback region have different identities.
//! Dragging a region must never replace the frame in the inspector.
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use super::controls::{context_button, playback_controls};
use super::frame::render_pcm;
use super::*;
use crate::{
    components::{choice, divider, readout, tool, toolbar_icon},
    design::metrics,
    stores::MonitorMode,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use rust_i18n::t;

pub(super) fn duration_selector(
    services: &AppServices,
    seconds: u32,
    tools: AudioTools,
    cx: &App,
) -> gpui::Div {
    const DURATIONS: [(&str, u32); 4] = [("1 s", 1), ("5 s", 5), ("10 s", 10), ("30 s", 30)];
    let svc = services.clone();
    let context = services.audio_context.read(cx);
    let set = move |seconds, w: &mut Window, cx: &mut App| {
        svc.dispatch(AppCommand::SetAudioWindow(seconds), Some(w), cx);
        w.focus(&svc.audio_context.read(cx).focus.clone(), cx)
    };
    let picker = if tools.narrow() {
        tool("audio-window-menu")
            .label(format!("{seconds} s"))
            .accessibility_label(t!("audio_span", seconds = seconds).into_owned())
            .tooltip(t!("audio_span_hint"))
            .dropdown_caret(true)
            .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
                for (label, n) in DURATIONS {
                    let set = set.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(n == seconds)
                            .on_click(move |_, w, cx| set(n, w, cx)),
                    );
                }
                menu
            })
            .into_any_element()
    } else {
        segmented(
            "audio-window",
            t!("audio_context_length"),
            seconds,
            &DURATIONS,
            set,
        )
        .into_any_element()
    };
    div()
        .flex()
        .flex_none()
        .gap_2()
        .items_center()
        .child(divider())
        .when(!tools.compact(), |row| row.child(t!("audio_window")))
        .child(picker)
        .when(context.appended, |row| {
            row.child(
                context_button(services, "refresh-context", |state, cx| state.refresh(cx))
                    .label(t!("audio_refresh"))
                    .tooltip(t!("audio_refresh_hint"))
                    .ghost(),
            )
        })
}

pub(super) fn render_audio(
    services: &AppServices,
    frame: FrameId,
    rem: gpui::Pixels,
    cx: &App,
) -> AnyElement {
    let context = services.audio_context.read(cx);
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let full = tab.analysis_view == AnalysisView::Audio;
    let panel = div()
        .w_full()
        .flex_1()
        .flex()
        .flex_col()
        .text_size(metrics().small)
        .text_color(colors::text_secondary());
    if !full || tab.audio_focus.scope == AudioScope::Frame {
        let svc = services.clone();
        let toolbar = div()
            .flex()
            .flex_none()
            .items_center()
            .flex_wrap()
            .gap_1()
            .when(!full, |row| {
                row.child(
                    tool("open-audio-analysis")
                        .label(t!("audio_listen"))
                        .icon(IconName::AudioLines)
                        .on_click(move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::SetAnalysisView(AnalysisView::Audio),
                                Some(w),
                                cx,
                            )
                        }),
                )
            });
        return render_pcm(services, panel.min_h(px(275.)).gap_2().p_3(), toolbar, cx);
    }
    let panel = panel.track_focus(&context.focus);
    if context.needs_pin(cx) {
        let svc = services.clone();
        return panel
            .items_center()
            .justify_center()
            .gap_3()
            .child(t!("audio_moving"))
            .child(
                crate::components::action("pin-live-audio")
                    .label(t!("audio_hold"))
                    .outline()
                    .on_click(move |_, w, cx| {
                        svc.dispatch(AppCommand::SetLiveFollow(false), Some(w), cx)
                    }),
            )
            .into_any_element();
    }
    let Some(plot) = context.visible_plot(cx) else {
        let mut panel = panel.items_center().justify_center().p_4().gap_2();
        if let Some(reason) = &context.error {
            panel = panel
                .child(
                    div()
                        .text_color(colors::warning())
                        .child(t!("audio_context_failed")),
                )
                .child(reason.to_string())
                .child(
                    context_button(services, "retry-audio-window", |state, cx| {
                        state.refresh(cx)
                    })
                    .label(t!("open_retry"))
                    .outline(),
                );
        } else {
            panel = panel.child(t!("audio_computing"));
        }
        return panel.into_any_element();
    };
    panel
        .min_h(context::minimum_height(rem, plot.data.channels.len()))
        .child(context::render_charts(
            services,
            plot.data.clone(),
            plot.image.clone(),
            frame,
            plot.visible.clone(),
            plot.selection.clone(),
        ))
        .into_any_element()
}

/// Include only the immediately adjacent decoded units. Never manufacture
/// neighbors across a gap in the media clock.
fn nearby(
    data: &analyzer_playback::AudioContext,
    frame: FrameId,
    visible: Range<usize>,
    include_neighbors: bool,
) -> Option<Range<usize>> {
    let mut range = data.span(frame)?;
    if include_neighbors {
        let before = data.spans.partition_point(|s| s.frame_id < frame);
        let after = data.spans.partition_point(|s| s.frame_id <= frame);
        if let Some(prev) = before.checked_sub(1).and_then(|i| data.spans.get(i))
            && prev.samples.end == range.start
        {
            range.start = prev.samples.start;
        }
        if let Some(next) = data.spans.get(after)
            && next.samples.start == range.end
        {
            range.end = next.samples.end;
        }
    }
    let clipped = range.start.max(visible.start)..range.end.min(visible.end);
    let from = data
        .spans
        .partition_point(|s| s.samples.end <= clipped.start);
    (!clipped.is_empty()
        && data
            .spans
            .get(from)
            .is_some_and(|s| s.samples.start < clipped.end))
    .then_some(clipped)
}

/// Display and monitor choices are intentionally independent. Selecting a
/// frequency plane never mutes a channel or changes exported samples.
fn channel_controls(
    services: &AppServices,
    store: &AudioContextStore,
    cx: &App,
) -> Option<gpui::Div> {
    let plot = store.visible_plot(cx)?;
    let layout = &plot.data.pcm.layout;
    let mode = MonitorMode::for_layout(layout);
    if mode == MonitorMode::Mono {
        return None;
    }
    let mut choices = vec![(t!("audio_heat_all").into_owned(), None)];
    choices.extend((0..layout.len()).map(|i| (frame::channel_name(layout, i), Some(i))));
    let shown = plot.heat_channel;
    let current = choices.iter().find(|(_, i)| *i == shown)?.0.clone();
    let selected = plot.requested_channel;
    let title = t!("audio_heat_plane", channel = current).into_owned();
    // A menu can stay open while the user switches records. A numeric
    // channel belongs to the window that supplied its speaker labels.
    let owner = Arc::downgrade(&plot.data);
    let heat_owner = owner.clone();
    let audio = services.audio_context.clone();
    let heat = tool("audio-heat-plane")
        .label(title.clone())
        .accessibility_label(title)
        .tooltip(t!("audio_heat_hint"))
        .dropdown_caret(true)
        .dropdown_menu_with_anchor(gpui::Anchor::BottomLeft, move |mut menu, _, _| {
            for (label, channel) in choices.iter().cloned() {
                let audio = audio.clone();
                let owner = heat_owner.clone();
                menu = menu.item(
                    PopupMenuItem::new(label)
                        .checked(channel == selected)
                        .on_click(move |_, w, cx| {
                            if !audio.read(cx).owns_window(&owner, cx) {
                                return;
                            }
                            w.focus(&audio.read(cx).focus.clone(), cx);
                            audio.update(cx, |state, cx| state.show_spectrum(channel, cx));
                        }),
                );
            }
            menu
        });
    let option = |id: ElementId, route, title: String, detail: String| {
        let audio = services.audio_context.clone();
        let owner = owner.clone();
        choice(id, store.channel == Some(route))
            .label(title)
            .accessibility_label(detail.clone())
            .tooltip(detail)
            .on_click(move |_, w, cx| {
                if !audio.read(cx).owns_window(&owner, cx) {
                    return;
                }
                w.focus(&audio.read(cx).focus.clone(), cx);
                audio.update(cx, |state, cx| state.listen(route, cx));
            })
    };
    let mut controls = div()
        .w_full()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(heat)
        .when(shown != selected, |row| row.child(t!("audio_heat_loading")))
        .child(divider())
        .child(t!("audio_monitor"));
    if mode.can_mix() {
        let label = if mode == MonitorMode::Stereo {
            t!("audio_stereo")
        } else {
            t!("audio_downmix")
        }
        .into_owned();
        let description = if mode == MonitorMode::Downmix {
            format!("{label} · {}", t!("audio_downmix_hint"))
        } else {
            format!("{} · {label}", t!("audio_channel_select"))
        };
        controls = controls.child(option(
            "listen-mix".into(),
            ListenChannel::Mix,
            label,
            description,
        ));
    }
    for i in 0..layout.len() {
        let label = frame::channel_name(layout, i);
        controls = controls.child(option(
            ("listen-solo", i).into(),
            ListenChannel::Solo(i),
            layout.label(i),
            t!("audio_solo", channel = label).into_owned(),
        ));
    }
    let hint = match (store.channel, mode) {
        (Some(ListenChannel::Solo(i)), _) => {
            Some(t!("audio_solo", channel = frame::channel_name(layout, i)))
        }
        (_, MonitorMode::Downmix) => Some(t!("audio_downmix_hint")),
        (_, MonitorMode::DualMono) => Some(t!("audio_dual_mono_hint")),
        (_, MonitorMode::Discrete) => Some(t!("audio_discrete_hint")),
        _ => None,
    };
    Some(controls.when_some(hint, |row, hint| {
        row.child(
            readout("monitor-policy", hint.clone())
                .min_w_0()
                .text_color(colors::text_secondary())
                .child(hint),
        )
    }))
}

pub(super) fn transport(
    services: &AppServices,
    frame: FrameId,
    tools: AudioTools,
    cx: &App,
) -> Option<gpui::Stateful<gpui::Div>> {
    let context = services.audio_context.read(cx);
    let plot = context.visible_plot(cx)?;
    let data = &plot.data;
    let range = plot.range();
    let rate = f64::from(data.pcm.sample_rate);
    let covered = plot.covered_samples();
    let selected = plot.selection.is_some();
    let zoomed = plot.visible != (0..data.samples());
    let caption = if selected {
        t!("audio_selection")
    } else if zoomed {
        t!("audio_visible")
    } else {
        t!("audio_actual")
    };
    let duration = range.len() as f64 * 1000. / rate;
    let elapsed = context
        .playhead()
        .map(|n| n.saturating_sub(range.start) as f64 * 1000. / rate);
    let clock = if duration >= 1000. {
        let prefix = elapsed.map_or_else(String::new, |ms| format!("{:.3} / ", ms / 1000.));
        format!("{prefix}{:.3} s", duration / 1000.)
    } else {
        let prefix = elapsed.map_or_else(String::new, |ms| format!("{ms:.2} / "));
        format!("{prefix}{duration:.2} ms")
    };
    let ms = |n: usize| data.start_us as f64 / 1000. + n as f64 * 1000. / rate;
    let single_keys = cx
        .global::<crate::platform::preferences::DesktopSettings>()
        .single_keys;
    let range_info = if selected {
        t!("audio_window_samples", start = ms(range.start) : {:.2}, end = ms(range.end) : {:.2}, samples = range.len()).into_owned()
    } else if single_keys {
        t!("audio_interact").into_owned()
    } else {
        t!("audio_select_hint").into_owned()
    };
    let listening = plot.playout.as_ref().and_then(|mode| mode.active());
    let status = if covered < range.len() {
        let gap = (range.len() - covered) as f64 * 1000. / rate;
        let filled = plot.synthesized_samples() as f64 * 1000. / rate;
        if filled > 0. {
            t!("audio_conceal_active", gap = gap : {:.2}, filled = filled : {:.2}).into_owned()
        } else if listening.is_some_and(|audio| audio.has_replacement(range.clone())) {
            t!("audio_conceal_partial", gap = gap : {:.2}).into_owned()
        } else if covered == 0 {
            t!("audio_empty_hint").into_owned()
        } else {
            t!("audio_gap_hint", duration = gap : {:.2}).into_owned()
        }
    } else {
        String::new()
    };
    let exact = nearby(data, frame, plot.visible.clone(), false);
    let neighbors = nearby(data, frame, plot.visible.clone(), true)
        .filter(|range| Some(range) != exact.as_ref());
    let select = |id, label: Cow<'static, str>, selection: Option<Range<usize>>| {
        let disabled = selection.is_none();
        let active = selection.is_some() && plot.selection == selection;
        crate::components::toggle(
            context_button(services, id, move |state, cx| {
                if let Some(range) = selection.clone() {
                    state.select(Some(range), cx)
                }
            })
            .label(label)
            .ghost()
            .disabled(disabled),
            active,
        )
    };
    let play = playback_controls(
        services,
        context,
        plot.can_listen() && context.channel.is_some(),
        selected,
        single_keys,
        tools,
    );
    let zoom = context_button(services, "context-zoom", |s, cx| s.zoom(false, cx))
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::ZoomIn, t!("audio_zoom"), true)
        })
        .when(!tools.compact(), |b| b.label(t!("audio_zoom")))
        .outline()
        .disabled(!selected || covered == 0);
    let fit = context_button(services, "context-fit", |s, cx| s.zoom(true, cx))
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::RotateCcw, t!("audio_reset"), true)
        })
        .when(!tools.compact(), |b| b.label(t!("audio_reset")))
        .ghost()
        .tooltip(t!("audio_reset_hint"))
        .disabled(!selected && !zoomed);
    let target = if selected {
        t!("audio_save_selection")
    } else {
        t!("audio_save_window")
    };
    let export = context_button(services, "context-export", |s, cx| s.save_wave(cx))
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::Download, target.clone(), true)
        })
        .when(!tools.compact(), |b| b.label(target.clone()))
        .tooltip(t!("audio_save_hint", action = target).into_owned())
        .outline()
        .disabled(covered == 0);
    let regions = div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(
            select("listen-current", t!("audio_select_frame"), exact)
                .tooltip(t!("audio_frame_hint")),
        )
        .child(
            select("listen-around", t!("audio_neighbors"), neighbors)
                .tooltip(t!("audio_neighbors_hint")),
        );
    let row = div()
        .id("listen-actions")
        .w_full()
        .flex_none()
        .overflow_x_scroll()
        .flex()
        .items_center()
        .gap_1()
        .whitespace_nowrap()
        .when(tools.narrow(), |row| row.flex_wrap())
        .child(play)
        .when_some(plot.playout.as_ref(), |row, mode| {
            let owner = Arc::downgrade(data);
            let label = if mode.preparing() {
                t!("audio_conceal_cancel")
            } else {
                t!("audio_conceal")
            };
            row.child(crate::components::toggle(
                context_button(services, "context-conceal", move |state, cx| {
                    if state.owns_window(&owner, cx) {
                        state.toggle_concealment(cx);
                    }
                })
                .label(label)
                .tooltip(t!("audio_conceal_hint"))
                .ghost(),
                listening.is_some(),
            ))
        })
        .when(!tools.narrow(), |row| row.child(divider()))
        .child(regions)
        .child(div().flex_1())
        .child(
            div()
                .flex_none()
                .flex()
                .gap_1()
                .child(zoom)
                .child(fit)
                .child(export),
        );
    let summary = format!("{caption} · {clock}");
    // With six speaker buttons and large text a narrow stage can need
    // several rows. Keep the timeline visible and the controls scrollable.
    let height = services.viewport.read(cx).stage_size.get().height;
    Some(
        div()
            .id("audio-playback-controls")
            .w_full()
            .max_h((height * 0.42).max(metrics().control * 2.))
            .overflow_y_scroll()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .when(tools.compact(), |bar| bar.px_2().py_1())
            .when(!tools.compact(), |bar| bar.px_3().py_2())
            .bg(colors::bg_panel())
            .border_t_1()
            .border_color(colors::border())
            .text_size(metrics().small)
            .child(row)
            .children(channel_controls(services, context, cx))
            .child(
                div()
                    .w_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_x_3()
                    .gap_y_1()
                    .child(
                        readout("audio-duration", summary.clone())
                            .text_color(colors::accent())
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(summary),
                    )
                    .when(!tools.compact() || selected || status.is_empty(), |row| {
                        row.child(
                            readout("audio-range", range_info.clone())
                                .text_color(colors::text_secondary())
                                .child(range_info),
                        )
                    })
                    .child(div().flex_1())
                    .when(data.skipped > 0, |row| {
                        row.child(t!("audio_skipped", count = data.skipped).into_owned())
                    })
                    .when(!status.is_empty(), |row| {
                        row.child(
                            readout("audio-gap", status.clone())
                                .text_color(colors::warning())
                                .child(status),
                        )
                    }),
            )
            .when_some(
                plot.playout.as_ref().and_then(|mode| mode.error()),
                |el, error| {
                    el.child(
                        div().text_color(colors::danger()).child(
                            t!("audio_conceal_failed", reason = error.to_string()).into_owned(),
                        ),
                    )
                },
            )
            .when_some(
                listening.and_then(|data| data.first_failure()),
                |el, (id, _)| {
                    el.child(
                        div()
                            .text_color(colors::warning())
                            .child(t!("audio_conceal_skipped", id = id.0).into_owned()),
                    )
                },
            )
            .when_some(context.playback_error.as_ref(), |el, error| {
                el.child(
                    div()
                        .text_color(colors::danger())
                        .child(t!("audio_fallback", reason = error.user_message()).into_owned()),
                )
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::demo::DEMO_AAC_ADTS;
    use analyzer_runtime::context::analyze_audio_context;
    #[test]
    fn playback_regions_never_cross_a_missing_packet_or_hidden_edge() {
        let session =
            analyzer_inputs::Inputs::from_bytes("test.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let mut data = analyze_audio_context(
            crate::playback().audio(),
            &session,
            FrameId(1),
            1,
            &false.into(),
        )
        .unwrap();
        assert_eq!(
            nearby(&data, FrameId(1), 0..data.samples(), false),
            Some(1024..2048)
        );
        assert_eq!(nearby(&data, FrameId(1), 128..3000, true), Some(128..3000));
        data.spans.remove(2);
        assert_eq!(
            nearby(&data, FrameId(1), 0..data.samples(), true),
            Some(0..2048)
        );
        assert_eq!(nearby(&data, FrameId(2), 0..data.samples(), true), None);
        assert_eq!(
            nearby(&data, FrameId(3), 0..data.samples(), true),
            Some(3072..5120)
        );
    }
}
