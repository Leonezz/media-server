//! Composition and playback actions for the active audio window.
use super::*;
use crate::components::toolbar_icon;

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
        "单帧分析",
        current,
        &[
            ("采样波形", AudioPlot::Waveform),
            ("幅度谱", AudioPlot::Spectrum),
        ],
        move |plot, window, cx| svc.dispatch(AppCommand::SetAudioPlot(plot), Some(window), cx),
    )
}

pub(super) fn scope_selector(services: &AppServices, current: AudioScope) -> gpui::Div {
    let svc = services.clone();
    segmented(
        "audio-scope",
        "音频范围",
        current,
        &[
            ("时频上下文", AudioScope::Context),
            ("单帧", AudioScope::Frame),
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
        AudioPlot::Spectrum => ("上一频点", "下一频点", "随各帧最强的非直流频点移动"),
        AudioPlot::Waveform => ("上一采样点", "下一采样点", "清除采样探针"),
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
                    "跟随主峰"
                } else {
                    "清除"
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
        Some(PlaybackStatus::Opening) => ("打开中…", IconName::Play, "正在打开音频输出"),
        Some(PlaybackStatus::Playing(_)) => ("暂停", IconName::Pause, "暂停试听 · Space"),
        Some(PlaybackStatus::Paused(_)) => ("继续", IconName::Play, "继续试听 · Space"),
        _ if selected => ("试听选区", IconName::Play, "播放选中范围 · Space"),
        _ => ("试听窗口", IconName::Play, "播放当前可见窗口 · Space"),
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
        "停止",
        tools.compact(),
    )
    .tooltip("停止并返回试听起点")
    .outline()
    .disabled(status.is_none());
    let repeat = context_button(services, "audio-loop", AudioContextStore::toggle_repeat)
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::Repeat, "循环", true)
        })
        .when(!tools.compact(), |b| b.label("循环"))
        .tooltip("循环试听选区或当前窗口");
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
                "试听声道",
                context.channel,
                &[
                    ("立体声", ListenChannel::Both),
                    ("左 L", ListenChannel::Left),
                    ("右 R", ListenChannel::Right),
                ],
                move |channel, w, cx| {
                    w.focus(&audio.read(cx).focus.clone(), cx);
                    audio.update(cx, |state, cx| state.listen(channel, cx));
                },
            ))
        })
}
