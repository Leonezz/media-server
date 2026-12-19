//! The selected access unit and the playback region have different identities.
//! Dragging a region must never replace the frame in the inspector.
use super::controls::{context_button, playback_controls};
use super::frame::render_pcm;
use super::*;
use crate::{
    components::{divider, readout, tool, toolbar_icon},
    design::metrics,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use std::ops::Range;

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
            .accessibility_label(format!("上下文时长 · {seconds} s"))
            .tooltip("设置时频图的时间窗口")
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
        segmented("audio-window", "上下文时长", seconds, &DURATIONS, set).into_any_element()
    };
    div()
        .flex()
        .flex_none()
        .gap_2()
        .items_center()
        .child(divider())
        .when(!tools.compact(), |row| row.child("窗口"))
        .child(picker)
        .when(context.appended, |row| {
            row.child(
                context_button(services, "refresh-context", |state, cx| state.refresh(cx))
                    .label("更新")
                    .tooltip("将新收到的音频纳入此窗口")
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
                        .label("分析并试听")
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
            .child("跟随直播时窗口会持续移动。固定当前帧后可查看波形和时频图，采集继续。")
            .child(
                crate::components::action("pin-live-audio")
                    .label("固定当前帧")
                    .outline()
                    .on_click(move |_, w, cx| {
                        svc.dispatch(AppCommand::SetLiveFollow(false), Some(w), cx)
                    }),
            )
            .into_any_element();
    }
    let Some(plot) = &context.plot else {
        let mut panel = panel.items_center().justify_center().p_4().gap_2();
        if let Some(reason) = &context.error {
            panel = panel
                .child(
                    div()
                        .text_color(colors::warning())
                        .child("无法生成时频上下文"),
                )
                .child(reason.to_string())
                .child(
                    context_button(services, "retry-audio-window", |state, cx| {
                        state.refresh(cx)
                    })
                    .label("重试")
                    .outline(),
                );
        } else {
            panel = panel.child("正在解码相邻音频并计算时频图…");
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
    data: &analyzer_decode::AudioContext,
    frame: FrameId,
    visible: Range<usize>,
    include_neighbors: bool,
) -> Option<Range<usize>> {
    let index = data
        .spans
        .binary_search_by_key(&frame, |s| s.frame_id)
        .ok()?;
    let mut range = data.spans[index].samples.clone();
    if include_neighbors {
        if let Some(prev) = index.checked_sub(1).and_then(|i| data.spans.get(i))
            && prev.samples.end == range.start
        {
            range.start = prev.samples.start;
        }
        if let Some(next) = data.spans.get(index + 1)
            && next.samples.start == range.end
        {
            range.end = next.samples.end;
        }
    }
    let clipped = range.start.max(visible.start)..range.end.min(visible.end);
    (!clipped.is_empty()).then_some(clipped)
}

pub(super) fn transport(
    services: &AppServices,
    frame: FrameId,
    tools: AudioTools,
    cx: &App,
) -> Option<gpui::Div> {
    let context = services.audio_context.read(cx);
    let plot = context.plot.as_ref()?;
    let data = &plot.data;
    let range = plot.range();
    let rate = f64::from(data.pcm.sample_rate);
    let covered = plot.covered_samples();
    let selected = plot.selection.is_some();
    let zoomed = plot.visible != (0..data.samples());
    let caption = if selected {
        "选区"
    } else if zoomed {
        "可见范围"
    } else {
        "实际窗口"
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
    let single_keys = services.engine.read(cx).single_keys;
    let range_info = if selected {
        format!(
            "{:.2}–{:.2} ms · 每声道 {} 样本",
            ms(range.start),
            ms(range.end),
            range.len()
        )
    } else if single_keys {
        "点击定位帧 · 拖动选区 · 空格播放或暂停".to_owned()
    } else {
        "点击定位帧 · 拖动选择试听范围".to_owned()
    };
    let status = if covered == 0 {
        "当前选区没有解码样本，无法测量或试听".to_owned()
    } else if covered < range.len() {
        let gap = (range.len() - covered) as f64 * 1000. / rate;
        format!("缺口 {gap:.2} ms · 试听和 WAV 以静音占位")
    } else {
        String::new()
    };
    let exact = nearby(data, frame, plot.visible.clone(), false);
    let neighbors = nearby(data, frame, plot.visible.clone(), true)
        .filter(|range| Some(range) != exact.as_ref());
    let select = |id, label: &'static str, selection: Option<Range<usize>>| {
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
        data.pcm.channels == 2,
        covered > 0,
        selected,
        single_keys,
        tools,
    );
    let zoom = context_button(services, "context-zoom", |s, cx| s.zoom(false, cx))
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::ZoomIn, "放大选区", true)
        })
        .when(!tools.compact(), |b| b.label("放大选区"))
        .outline()
        .disabled(!selected || covered == 0);
    let fit = context_button(services, "context-fit", |s, cx| s.zoom(true, cx))
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::RotateCcw, "复位", true)
        })
        .when(!tools.compact(), |b| b.label("复位"))
        .ghost()
        .tooltip("显示整个窗口并清除选区")
        .disabled(!selected && !zoomed);
    let target = if selected {
        "导出选区 WAV"
    } else {
        "导出窗口 WAV"
    };
    let export = context_button(services, "context-export", |s, cx| s.save_wave(cx))
        .when(tools.compact(), |b| {
            toolbar_icon(b, IconName::Download, target, true)
        })
        .when(!tools.compact(), |b| b.label(target))
        .tooltip(format!(
            "{target} · 保存所有声道的 32 位浮点 WAV，时间缺口以静音占位"
        ))
        .outline()
        .disabled(covered == 0);
    let regions = div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(
            select("listen-current", "选本帧", exact).tooltip("仅选取这帧在当前窗口内的解码样本"),
        )
        .child(
            select("listen-around", "含邻帧", neighbors)
                .tooltip("连同紧邻的前后帧一起选取，在时间缺口处停止"),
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
    Some(
        div()
            .w_full()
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
            .child(
                div()
                    .w_full()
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
                        row.child(format!("跳过 {} 帧", data.skipped))
                    })
                    .when(!status.is_empty(), |row| {
                        row.child(
                            readout("audio-gap", status.clone())
                                .text_color(colors::warning())
                                .child(status),
                        )
                    }),
            )
            .when_some(context.playback_error.as_ref(), |el, error| {
                el.child(
                    div().text_color(colors::danger()).child(
                        analyzer_app::messages::TEXT
                            .audio_fallback
                            .replace("{message}", error.user_message()),
                    ),
                )
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{AnalysisSession, demo::DEMO_AAC_ADTS};
    use analyzer_decode::analyze_audio_context;
    #[test]
    fn playback_regions_never_cross_a_missing_packet_or_hidden_edge() {
        let session = AnalysisSession::from_bytes("test.aac", DEMO_AAC_ADTS.into(), None).unwrap();
        let mut data = analyze_audio_context(&session, FrameId(1), 1, &false.into()).unwrap();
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
