//! Composition and playback actions for the active audio window.
use std::borrow::Cow;

use super::*;
use crate::components::toolbar_icon;
use rust_i18n::t;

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
/// Bind an open menu to the decode generation it describes. A delayed
/// click must not select a similarly numbered service in another tab.
pub(super) fn program_selector(
    services: &AppServices,
    tab: &analyzer_app::SessionState,
    params: &analyzer_app::AudioMetaSummary,
) -> Option<impl IntoElement + use<>> {
    use analyzer_playback::AudioProgram;
    use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};

    let current = tab.decode_program;
    if current.is_none() && params.program_choices().nth(1).is_none() {
        return None;
    }
    let selected = current.or_else(|| params.program_choices().next())?;
    let label = match selected {
        AudioProgram::Independent(id) => format!("P{id}"),
        AudioProgram::Complete(id) => format!("P{id}+"),
    };
    let mut entries = params
        .program_entries()
        .map(|(program, info)| {
            let label = match program {
                AudioProgram::Independent(id) => t!(
                    "audio_service_independent",
                    id = id,
                    count = info.independent_channels
                ),
                AudioProgram::Complete(id) => t!(
                    "audio_service_complete",
                    id = id,
                    count = info.dependent_substreams
                ),
            };
            (Some(program), label.into_owned())
        })
        .collect::<Vec<_>>();
    if entries.is_empty() {
        entries.push((None, t!("audio_service_default").into_owned()));
    }
    let owner = (tab.id, tab.decode_gen);
    let svc = services.clone();
    Some(
        crate::components::tool("audio-program-menu")
            .label(label.clone())
            .accessibility_label(t!("audio_service_select", current = label.clone()).into_owned())
            .tooltip(t!("audio_service_select", current = label).into_owned())
            .dropdown_caret(true)
            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |mut menu, _, _| {
                for (program, name) in entries.iter().cloned() {
                    let svc = svc.clone();
                    menu = menu.item(
                        PopupMenuItem::new(name)
                            .checked(program == Some(selected))
                            .on_click(move |_, window, cx| {
                                let engine = &svc.engine.read(cx).engine;
                                if engine
                                    .try_active_tab()
                                    .is_some_and(|tab| (tab.id, tab.decode_gen) == owner)
                                {
                                    svc.dispatch(
                                        AppCommand::SetAudioProgram(program),
                                        Some(window),
                                        cx,
                                    );
                                }
                            }),
                    );
                }
                menu
            }),
    )
}

pub(super) fn view_selector(services: &AppServices, current: AudioPlot) -> gpui::Div {
    let svc = services.clone();
    segmented(
        "audio-view",
        t!("audio_analysis"),
        current,
        &[
            (t!("audio_waveform"), AudioPlot::Waveform),
            (t!("audio_spectrum"), AudioPlot::Spectrum),
        ],
        move |plot, window, cx| svc.dispatch(AppCommand::SetAudioPlot(plot), Some(window), cx),
    )
}

pub(super) fn scope_selector(services: &AppServices, current: AudioScope) -> gpui::Div {
    let svc = services.clone();
    segmented(
        "audio-scope",
        t!("audio_scope"),
        current,
        &[
            (t!("audio_context"), AudioScope::Context),
            (t!("audio_frame"), AudioScope::Frame),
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
            t!("audio_prev_bin"),
            t!("audio_next_bin"),
            t!("audio_follow_hint"),
        ),
        AudioPlot::Waveform => (
            t!("audio_prev_sample"),
            t!("audio_next_sample"),
            t!("audio_clear_probe"),
        ),
    };
    let action = |id, label: Cow<'static, str>, tip: Cow<'static, str>, value: Option<usize>| {
        let svc = services.clone();
        let command = match plot {
            AudioPlot::Spectrum => AppCommand::SetSpectrumBin(value),
            AudioPlot::Waveform => AppCommand::SetAudioSample(value),
        };
        Button::new(id)
            .xsmall()
            .outline()
            .label(label)
            .tooltip(tip.clone())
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
        .child(action("probe-prev", "−".into(), prev, previous).disabled(previous.is_none()))
        .child(action("probe-next", "+".into(), next, following).disabled(following.is_none()))
        .child(
            action(
                "probe-clear",
                if plot == AudioPlot::Spectrum {
                    t!("audio_follow")
                } else {
                    t!("audio_clear")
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
    playable: bool,
    selected: bool,
    shortcuts: bool,
    tools: AudioTools,
) -> impl IntoElement + use<> {
    let status = context.playback_status();
    let (label, icon, tip) = match status {
        Some(PlaybackStatus::Opening) => (
            t!("audio_opening"),
            IconName::Play,
            t!("audio_opening_output"),
        ),
        Some(PlaybackStatus::Playing(_)) => {
            (t!("audio_pause"), IconName::Pause, t!("audio_pause_hint"))
        }
        Some(PlaybackStatus::Paused(_)) => {
            (t!("audio_resume"), IconName::Play, t!("audio_resume_hint"))
        }
        _ if selected => (
            t!("audio_play_selection"),
            IconName::Play,
            t!("audio_selection_hint"),
        ),
        _ => (
            t!("audio_play_window"),
            IconName::Play,
            t!("audio_window_hint"),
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
        tip.trim_end_matches(" · Space").to_owned().into()
    })
    .primary()
    .when(!tools.narrow(), |b| b.min_w(rems(5.5)))
    .disabled(!playable || matches!(status, Some(PlaybackStatus::Opening)));
    let stop = toolbar_icon(
        context_button(services, "audio-stop", AudioContextStore::stop),
        IconName::Square,
        t!("audio_stop"),
        tools.compact(),
    )
    .tooltip(t!("audio_stop_hint"))
    .outline()
    .disabled(status.is_none());
    let repeat = context_button(services, "audio-loop", AudioContextStore::toggle_repeat)
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::Repeat, t!("audio_loop"), true)
        })
        .when(!tools.compact(), |b| b.label(t!("audio_loop")))
        .tooltip(t!("audio_loop_hint"));
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(play)
        .child(stop)
        .child(crate::components::toggle(repeat.ghost(), context.repeat))
}
