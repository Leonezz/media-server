use super::AnalyzerWorkbench;
use crate::{
    components::{AppearancePicker, segmented},
    design::colors,
};
use analyzer_app::AnalysisView;
use gpui::{Context, ParentElement, Styled, Window, div, px};
use gpui_kit::component::{
    Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
};

impl AnalyzerWorkbench {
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
            let width = (window.viewport_size().width - px(32.)).clamp(px(280.), px(492.) * crate::design::current().text_size.factor());
            dialog
                .title("Appearance & layout")
                .w(width)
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
                                .child("Single-key shortcuts"),
                        )
                        .child(segmented(
                            "preferences-keys",
                            "Single-key shortcuts",
                            single_keys,
                            &[("Off", false), ("On", true)],
                            move |enabled, _, cx| {
                                keys.update(cx, |store, cx| {
                                    store.single_keys = enabled;
                                    cx.notify()
                                });
                            },
                        )),
                )
                .child(
                    div()
                        .pt_2()
                        .border_t_1()
                        .border_color(colors::border())
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(div().text_xs().text_color(colors::text_secondary())
                            .child("⌘G  Go to    ·    ⌘K  Commands    ·    F6 / ⇧F6  Move focus"))
                        .child(div().text_xs().text_color(colors::text_secondary())
                            .child(if single_keys {"1–5  Views    ·    [ ]  Records    ·    M  Mark    ·    F  Focus    ·    Esc  Restore"} else {"Letters, numbers, Space and punctuation shortcuts are off."}))
                        .child(div().text_sm().child(format!("{} layout", view.label())))
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_secondary())
                                .child(layout_hint(view)),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    Button::new("reset-layout")
                                        .small()
                                        .outline()
                                        .label("Restore default layout")
                                        .on_click(move |_, w, cx| {
                                            let _ = root.update(cx, |app, cx| {
                                                app.views.reset_layout(view, cx);
                                                if view == AnalysisView::Bitstream {
                                                    app.bitstream.update(cx, |panel,cx|panel.reset_layout(cx));
                                                }
                                                cx.notify()
                                            });
                                            w.close_dialog(cx);
                                        }),
                                )
                                .child(
                                    Button::new("preferences-done")
                                        .primary()
                                        .small()
                                        .label("Done")
                                        .on_click(|_, w, cx| w.close_dialog(cx)),
                                ),
                        ),
                )
        });
    }
}

fn layout_hint(view: AnalysisView) -> &'static str {
    match view {
        AnalysisView::Overview => {
            "The timeline can be hidden. Other views keep their own arrangement."
        }
        AnalysisView::Timing => {
            "Drag the divider to size the selection pane. Use Focus to hide it temporarily."
        }
        AnalysisView::Bitstream => {
            "Drag the dividers to size the list, syntax tree and bytes. Narrow windows adapt automatically."
        }
        AnalysisView::Video | AnalysisView::Audio => {
            "Use Records and Timeline to choose your panels. Focus hides both temporarily."
        }
    }
}
