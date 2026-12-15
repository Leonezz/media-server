//! Composition and playback actions for the active audio window.
use super::*;
pub(super) fn segment(button: Button, selected: bool) -> Button {
    let button = button.selected(selected).toggled(selected);
    if selected {
        button.primary()
    } else {
        button.outline()
    }
}

pub(super) fn view_selector(services: &AppServices, current: AudioPlot) -> gpui::Div {
    let svc = services.clone();
    segmented(
        "audio-view",
        "Single frame",
        current,
        &[
            ("Waveform", AudioPlot::Waveform),
            ("Spectrum", AudioPlot::Spectrum),
        ],
        move |plot, window, cx| svc.dispatch(AppCommand::SetAudioPlot(plot), Some(window), cx),
    )
}

pub(super) fn scope_selector(services: &AppServices, current: AudioScope) -> gpui::Div {
    let svc = services.clone();
    segmented(
        "audio-scope",
        "Audio scope",
        current,
        &[
            ("Context", AudioScope::Context),
            ("Frame", AudioScope::Frame),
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
            "Previous frequency bin",
            "Next frequency bin",
            "Clear the frequency probe",
        ),
        AudioPlot::Waveform => ("Previous sample", "Next sample", "Clear the sample probe"),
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
        .child(action("probe-clear", "Clear", clear, None).disabled(selected.is_none()))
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
    Button::new(id).xsmall().on_click(move |_, window, cx| {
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
    .tooltip(if shortcuts {
        tip
    } else {
        tip.trim_end_matches(" · Space")
    })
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
