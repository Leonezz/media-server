//! Composition and playback actions for the active audio window.
use super::*;
use crate::components::toolbar_icon;
use analyzer_app::tr;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum AudioTools {
    Full,
    Compact,
    Narrow,
}

impl AudioTools {
    pub(super) fn for_width(width: gpui::Pixels) -> Self {
        // Measured inside the actual media stage, after the optional panels.
        if width < px(570.) {
            Self::Narrow
        } else if width < px(820.) {
            Self::Compact
        } else {
            Self::Full
        }
    }

    pub(super) fn compact(self) -> bool {
        self != Self::Full
    }

    pub(super) fn narrow(self) -> bool {
        self == Self::Narrow
    }
}
pub(super) fn view_selector(services: &AppServices, current: AudioPlot) -> gpui::Div {
    let svc = services.clone();
    segmented(
        "audio-view",
        tr!(audio_analysis),
        current,
        &[
            (tr!(audio_waveform), AudioPlot::Waveform),
            (tr!(audio_spectrum), AudioPlot::Spectrum),
        ],
        move |plot, window, cx| svc.dispatch(AppCommand::SetAudioPlot(plot), Some(window), cx),
    )
}

pub(super) fn scope_selector(services: &AppServices, current: AudioScope) -> gpui::Div {
    let svc = services.clone();
    segmented(
        "audio-scope",
        tr!(audio_scope),
        current,
        &[
            (tr!(audio_context), AudioScope::Context),
            (tr!(audio_frame), AudioScope::Frame),
        ],
        move |scope, window, cx| {
            svc.dispatch(AppCommand::SetAudioScope(scope), Some(window), cx);
            if scope == AudioScope::Context {
                window.focus(&svc.audio_context.read(cx).focus.clone(), cx);
            }
        },
    )
}

/// Time and frequency probes share stepping, clearing and accessibility.
/// The index is zero-based and never wraps into a neighboring access unit.
pub(super) fn probe_controls(
    services: &AppServices,
    plot: AudioPlot,
    selected: Option<usize>,
    count: usize,
    caption: String,
    legend: String,
) -> gpui::Div {
    let (prev, next, clear) = match plot {
        AudioPlot::Spectrum => (
            tr!(audio_prev_bin),
            tr!(audio_next_bin),
            tr!(audio_follow_hint),
        ),
        AudioPlot::Waveform => (
            tr!(audio_prev_sample),
            tr!(audio_next_sample),
            tr!(audio_clear_probe),
        ),
    };
    let action = |id, label: &'static str, tip: &'static str, value: Option<usize>| {
        let svc = services.clone();
        let command = match plot {
            AudioPlot::Spectrum => AppCommand::SetSpectrumBin(value),
            AudioPlot::Waveform => AppCommand::SetAudioSample(value),
        };
        Button::new(id)
            .xsmall()
            .outline()
            .label(label)
            .tooltip(tip)
            .accessibility_label(tip)
            .on_click(move |_, w, cx| svc.dispatch(command.clone(), Some(w), cx))
    };
    let previous = selected.and_then(|i| i.checked_sub(1));
    let following = selected
        .map_or(Some(0), |i| i.checked_add(1))
        .filter(|&n| n < count);
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .py_1()
        .child(
            crate::components::readout("probe-position", format!("{caption} · {legend}"))
                .text_color(colors::text_primary())
                .child(caption),
        )
        .child(action("probe-prev", "−", prev, previous).disabled(previous.is_none()))
        .child(action("probe-next", "+", next, following).disabled(following.is_none()))
        .child(
            action(
                "probe-clear",
                if plot == AudioPlot::Spectrum {
                    tr!(audio_follow)
                } else {
                    tr!(audio_clear)
                },
                clear,
                None,
            )
            .disabled(selected.is_none()),
        )
        .child(legend)
}

// A click on a GPUI button can leave the previous text input focused. Keep
// keyboard playback available after a toolbar operation.
pub(super) fn context_button(
    services: &AppServices,
    id: impl Into<ElementId>,
    action: impl Fn(&mut AudioContextStore, &mut Context<AudioContextStore>) + 'static,
) -> Button {
    let audio = services.audio_context.clone();
    crate::components::action(id).on_click(move |_, window, cx| {
        window.focus(&audio.read(cx).focus.clone(), cx);
        audio.update(cx, &action);
    })
}

pub(super) fn playback_controls(
    services: &AppServices,
    context: &AudioContextStore,
    stereo: bool,
    playable: bool,
    selected: bool,
    shortcuts: bool,
    tools: AudioTools,
) -> impl IntoElement + use<> {
    let status = context.playback_status();
    let (label, icon, tip) = match status {
        Some(PlaybackStatus::Opening) => (
            tr!(audio_opening),
            IconName::Play,
            tr!(audio_opening_output),
        ),
        Some(PlaybackStatus::Playing(_)) => {
            (tr!(audio_pause), IconName::Pause, tr!(audio_pause_hint))
        }
        Some(PlaybackStatus::Paused(_)) => {
            (tr!(audio_resume), IconName::Play, tr!(audio_resume_hint))
        }
        _ if selected => (
            tr!(audio_play_selection),
            IconName::Play,
            tr!(audio_selection_hint),
        ),
        _ => (
            tr!(audio_play_window),
            IconName::Play,
            tr!(audio_window_hint),
        ),
    };
    let play = toolbar_icon(
        context_button(services, "audio-play", |state, cx| {
            state.toggle_playback(cx);
        }),
        icon,
        label,
        tools.narrow(),
    )
    .tooltip(if shortcuts {
        tip
    } else {
        tip.trim_end_matches(" · Space")
    })
    .primary()
    .when(!tools.narrow(), |b| b.min_w(rems(5.5)))
    .disabled(!playable || matches!(status, Some(PlaybackStatus::Opening)));
    let stop = toolbar_icon(
        context_button(services, "audio-stop", AudioContextStore::stop),
        IconName::Square,
        tr!(audio_stop),
        tools.compact(),
    )
    .tooltip(tr!(audio_stop_hint))
    .outline()
    .disabled(status.is_none());
    let repeat = context_button(services, "audio-loop", AudioContextStore::toggle_repeat)
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::Repeat, tr!(audio_loop), true)
        })
        .when(!tools.compact(), |b| b.label(tr!(audio_loop)))
        .tooltip(tr!(audio_loop_hint));
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(play)
        .child(stop)
        .child(crate::components::toggle(repeat.ghost(), context.repeat))
        .when(stereo, |row| {
            let audio = services.audio_context.clone();
            row.child(crate::components::divider()).child(segmented(
                "listen-channel",
                tr!(audio_channel_select),
                context.channel,
                &[
                    (tr!(audio_stereo), ListenChannel::Both),
                    (tr!(audio_left), ListenChannel::Left),
                    (tr!(audio_right), ListenChannel::Right),
                ],
                move |channel, w, cx| {
                    w.focus(&audio.read(cx).focus.clone(), cx);
                    audio.update(cx, |state, cx| state.listen(channel, cx));
                },
            ))
        })
}
