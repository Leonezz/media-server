use super::AnalyzerWorkbench;
use crate::{
    actions::*,
    components::{
        AppearancePicker, action, heading, keycap, primary, segmented, workspace::view_name,
    },
    design::{self, colors, metrics},
};
use analyzer_app::AnalysisView;
use gpui::{
    Action, Context, InteractiveElement as _, ParentElement as _, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use gpui_kit::component::WindowExt as _;

impl AnalyzerWorkbench {
    pub(super) fn open_keyboard(&self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        // Read the bindings while the workbench is still focused, before
        // the dialog enters an editing key context.
        let hint = |action: &dyn Action| window.keystroke_text_for(action, cx);
        let single_keys = self.services.engine.read(cx).single_keys;
        let mut groups = vec![
            (
                "定位与切换",
                vec![
                    ("切换操作区域", hint(&NextRegion)),
                    ("上一个区域", hint(&PrevRegion)),
                    (
                        "后退 / 前进",
                        format!("{}  /  {}", hint(&HistoryBack), hint(&HistoryForward)),
                    ),
                    ("定位记录、时间、字节或字段", hint(&GoTo)),
                    ("记录筛选", hint(&FocusFilter)),
                    ("命令与定位", hint(&OpenCommandPalette)),
                    ("上下文讲解", hint(&ToggleGuide)),
                ],
            ),
            (
                "检查当前区域",
                vec![
                    ("切换记录或移动字段", "↑ ↓".into()),
                    ("展开或折叠记录、语法分支", "→ ←".into()),
                    ("在 Hex 中逐字节移动", "← →".into()),
                    (
                        "上一或下一关键帧",
                        format!("{}  /  {}", hint(&PrevKeyframe), hint(&NextKeyframe)),
                    ),
                    ("关闭最上层面板或退出专注", hint(&DismissTransient)),
                ],
            ),
        ];
        if single_keys {
            groups.push((
                "单键操作",
                vec![
                    ("切换五个视图", "1 – 5".into()),
                    (
                        "上一帧 / 下一帧",
                        format!("{}  /  {}", hint(&PrevFrame), hint(&NextFrame)),
                    ),
                    ("标记当前位置", hint(&TogglePosition)),
                    ("下一个标记", hint(&NextPosition)),
                    ("专注当前视图", hint(&ToggleFocus)),
                    ("试听或暂停当前音频", "Space".into()),
                ],
            ));
        }
        window.open_dialog(cx, move |dialog, window, _| {
            let h = window.viewport_size().height;
            let body = div()
                .id("keyboard-shortcuts")
                .overflow_y_scroll()
                .max_h(h * 0.58)
                .text_size(metrics().font)
                .flex()
                .flex_col()
                .gap_3()
                .children(groups.iter().map(|(label, rows)| {
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(heading(*label))
                        .children(rows.iter().map(|(title, keys)| {
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .min_h(metrics().row)
                                .text_color(colors::text_secondary())
                                .child(*title)
                                .child(keycap(keys.clone()))
                        }))
                }));
            dialog
                .title("快捷键与区域导航")
                .w((window.viewport_size().width - px(32.)).min(px(472.)))
                .child(body)
                .child(
                    div()
                        .text_size(metrics().small)
                        .text_color(colors::text_muted())
                        .child(if single_keys {
                            "输入文本时，单键操作会自动暂停。可在「布局」中关闭。"
                        } else {
                            "单键操作已关闭。可在「布局」中重新打开。"
                        }),
                )
        });
    }

    pub(super) fn open_preferences(&self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let owner = cx.weak_entity();
        let engine = self.services.engine.clone();
        let view = engine.read(cx).active_tab().analysis_view;
        window.open_dialog(cx, move |dialog, window, cx| {
            let single_keys = engine.read(cx).single_keys;
            let keys = engine.clone();
            let root = owner.clone();
            let width = px(462.) * design::current().text_size.factor();
            let keys_picker = segmented(
                "preferences-keys",
                "单键操作",
                single_keys,
                &[("关闭", false), ("开启", true)],
                move |enabled, _, cx| {
                    keys.update(cx, |store, cx| {
                        store.single_keys = enabled;
                        cx.notify();
                    })
                },
            );
            let prefs = div()
                .id("preferences-scroll")
                .max_h(window.viewport_size().height * 0.60)
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(metrics().gap)
                .text_size(metrics().font)
                .child(AppearancePicker)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_2()
                        .child(div().text_color(colors::text_secondary()).child("单键操作"))
                        .child(keys_picker),
                )
                .child(layout_note(view));

            let reset = action("reset-layout")
                .outline()
                .label("恢复当前视图布局")
                .on_click(move |_, w, cx| {
                    let _ = root.update(cx, |app, cx| {
                        app.views.reset_layout(view, cx);
                        if view == AnalysisView::Bitstream {
                            app.bitstream.update(cx, |panel, cx| panel.reset_layout(cx));
                        }
                        cx.notify();
                    });
                    w.close_dialog(cx);
                });
            dialog.title("外观与布局").w(width).child(prefs).child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(reset)
                    .child(
                        primary("preferences-done")
                            .label("完成")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    ),
            )
        });
    }
}

fn layout_note(view: AnalysisView) -> gpui::Div {
    let note = match view {
        AnalysisView::Bitstream => "可拖动语法树和字节视图之间的分隔线。窄窗会自动改为上下排列。",
        AnalysisView::Overview => "记录列表、时间轴与其他视图的布局分别保存。",
        _ => "拖动分隔线调整列表和检查器宽度。窄窗用抽屉打开，退出专注后恢复原布局。",
    };
    div()
        .mt_2()
        .pt_3()
        .border_t_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap_2()
        .child(heading(format!("{}布局", view_name(view))))
        .child(
            div()
                .text_size(metrics().small)
                .text_color(colors::text_secondary())
                .child(note),
        )
}
