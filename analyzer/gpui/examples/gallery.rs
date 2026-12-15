//! Run with cargo run -p analyzer-gpui --example gallery.
extern crate gpui_kit as gpui;

use analyzer_gpui::{
    components::{
        AppearancePicker, KeyValueRow, MetricCard, PanelHeader, StatusBadge, card, card_title,
        heading, slots::RowSlot,
    },
    design::{self, colors},
};
use gpui::TaskExt as _;
use gpui::{
    App, AppContext as _, Bounds, Context, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled, Window, WindowBounds,
    WindowOptions, div, px, size,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

struct Gallery {
    selected: usize,
}

impl Render for Gallery {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = design::metrics();
        let width = window.viewport_size().width;
        let rows = [
            ("Key picture", "I", colors::keyframe(), "48,372 B"),
            ("Predicted picture", "P", colors::delta(), "1,485 B"),
            (
                "Bidirectional picture",
                "B",
                colors::bidirectional(),
                "682 B",
            ),
            ("Audio", "AAC", colors::audio(), "1,024 samples"),
            ("Transport", "HTTP", colors::config(), "107,728 B"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (text, tag, color, value))| {
            let left = div()
                .flex()
                .gap_2()
                .items_center()
                .child(StatusBadge::new(tag).tint(color).fixed_w(px(46.)))
                .child(text);
            RowSlot::new(
                ("example-record", i),
                format!("{text} · {tag} · {value}"),
                left,
                div().child(value),
            )
            .selected(self.selected == i)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = i;
                cx.notify()
            }))
        });
        let appearance = card()
            .flex_1()
            .child(card_title("Appearance"))
            .child(div().p_4().child(AppearancePicker));
        let list = card()
            .flex_1()
            .child(
                PanelHeader::new()
                    .left(heading("Records"))
                    .right(StatusBadge::new(format!("Selected #{}", self.selected)).accent()),
            )
            .children(rows)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .p_3()
                    .gap_2()
                    .child(
                        Button::new("open")
                            .primary()
                            .small()
                            .label("Next row")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected = (this.selected + 1) % 5;
                                cx.notify()
                            })),
                    )
                    .child(
                        Button::new("disabled")
                            .disabled(true)
                            .small()
                            .label("Unavailable"),
                    )
                    .child(StatusBadge::new("Waiting for bytes").warn())
                    .child(StatusBadge::new("Decode failed").danger()),
            );
        let pair = div().flex().gap_4();
        let pair = if width < px(890.) {
            pair.flex_col()
        } else {
            pair
        };
        div()
            .id("gallery")
            .size_full()
            .overflow_y_scroll()
            .bg(colors::deck())
            .text_size(metrics.font)
            .text_color(colors::text_primary())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .p_5()
                    .gap_4()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors::accent())
                            .child("YAMS   /   ANALYZER"),
                    )
                    .child(div().text_2xl().child("Component gallery"))
                    .child(pair.child(appearance).child(list))
                    .child(
                        card().child(card_title("Field inspection")).child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .p_4()
                                .gap_3()
                                .child(
                                    KeyValueRow::new("chunk_size", "0x1a4d0")
                                        .accent(colors::field()),
                                )
                                .child(KeyValueRow::new("chunk_data", "861824 bits"))
                                .child(KeyValueRow::new("Offset", "@107747:0")),
                        ),
                    )
                    .child(
                        card()
                            .flex_row()
                            .gap_4()
                            .p_4()
                            .child(MetricCard::new("Duration", "00:08:46.125"))
                            .child(MetricCard::new(
                                "Rows",
                                format!("{} px", f32::from(metrics.row)),
                            ))
                            .child(MetricCard::new("Sample rate", "48 kHz")),
                    ),
            )
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(|cx: &mut App| {
            gpui_kit::init(cx);
            design::Appearance::default().apply(cx);
            let bounds = Bounds::centered(None, size(px(1050.), px(710.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |_, cx| cx.new(|_| Gallery { selected: 1 }),
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
