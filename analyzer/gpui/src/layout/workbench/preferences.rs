use super::AnalyzerWorkbench;
use crate::{
    actions::*,
    components::{AppearancePicker, action, heading, keycap, primary, segmented},
    design::{self, colors, metrics},
};
use analyzer_app::AnalysisView;
use gpui::{
    Action, Context, InteractiveElement as _, ParentElement as _, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use gpui_kit::component::WindowExt as _;
use rust_i18n::t;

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
                t!("prefs_navigate"),
                vec![
                    (t!("prefs_switch"), hint(&NextRegion)),
                    (t!("prefs_previous"), hint(&PrevRegion)),
                    (
                        t!("prefs_history"),
                        format!("{}  /  {}", hint(&HistoryBack), hint(&HistoryForward)),
                    ),
                    (t!("prefs_locate"), hint(&GoTo)),
                    (t!("prefs_filter"), hint(&FocusFilter)),
                    (t!("workspace_commands"), hint(&OpenCommandPalette)),
                    (t!("prefs_guide"), hint(&ToggleGuide)),
                ],
            ),
            (
                t!("prefs_inspect"),
                vec![
                    (t!("prefs_move"), "↑ ↓".into()),
                    (t!("prefs_expand"), "→ ←".into()),
                    (t!("prefs_bytes"), "← →".into()),
                    (
                        t!("prefs_keyframes"),
                        format!("{}  /  {}", hint(&PrevKeyframe), hint(&NextKeyframe)),
                    ),
                    (t!("prefs_escape"), hint(&DismissTransient)),
                ],
            ),
        ];
        if single_keys {
            groups.push((
                t!("prefs_single"),
                vec![
                    (t!("prefs_views"), "1 – 5".into()),
                    (
                        t!("prefs_frames"),
                        format!("{}  /  {}", hint(&PrevFrame), hint(&NextFrame)),
                    ),
                    (t!("prefs_bookmark"), hint(&TogglePosition)),
                    (t!("action_next_mark"), hint(&NextPosition)),
                    (t!("prefs_focus"), hint(&ToggleFocus)),
                    (t!("prefs_play"), "Space".into()),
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
                        .child(heading(label.clone()))
                        .children(rows.iter().map(|(title, keys)| {
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .min_h(metrics().row)
                                .text_color(colors::text_secondary())
                                .child(title.clone())
                                .child(keycap(keys.clone()))
                        }))
                }));
            dialog
                .title(t!("action_shortcuts"))
                .w((window.viewport_size().width - px(32.)).min(px(472.)))
                .child(body)
                .child(
                    div()
                        .text_size(metrics().small)
                        .text_color(colors::text_muted())
                        .child(if single_keys {
                            t!("prefs_single_help")
                        } else {
                            t!("prefs_single_off")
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
                t!("prefs_single"),
                single_keys,
                &[(t!("control_off"), false), (t!("control_on"), true)],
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
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .text_color(colors::text_secondary())
                                .child(t!("language_label")),
                        )
                        .child(crate::layout::language_picker(cx)),
                )
                .child(AppearancePicker)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .text_color(colors::text_secondary())
                                .child(t!("prefs_single")),
                        )
                        .child(keys_picker),
                )
                .child(layout_note(view));

            let reset = action("reset-layout")
                .outline()
                .label(t!("prefs_reset"))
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
            dialog.title(t!("prefs_title")).w(width).child(prefs).child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(reset)
                    .child(
                        primary("preferences-done")
                            .label(t!("prefs_done"))
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    ),
            )
        });
    }
}

fn layout_note(view: AnalysisView) -> gpui::Div {
    let note = match view {
        AnalysisView::Bitstream => t!("prefs_syntax_hint"),
        AnalysisView::Overview => t!("prefs_layout_hint"),
        _ => t!("prefs_resize_hint"),
    };
    div()
        .mt_2()
        .pt_3()
        .border_t_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap_2()
        .child(heading(
            t!("prefs_layout", view = view.label()).into_owned(),
        ))
        .child(
            div()
                .text_size(metrics().small)
                .text_color(colors::text_secondary())
                .child(note),
        )
}
