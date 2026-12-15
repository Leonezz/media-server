use crate::design::{self, Accent, Density, TextSize, colors, metrics};
use gpui::{App, Div, IntoElement, ParentElement, RenderOnce, Styled, Window, div, px};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

/// Each action has its own tab stop and announces both the group and choice.
/// Explicit values keep the selection stable when options are reordered.
pub fn segmented<T: Copy + Eq + 'static>(
    id: &'static str,
    label: &'static str,
    current: T,
    options: &[(&'static str, T)],
    on_select: impl Fn(T, &mut Window, &mut App) + Clone + 'static,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .bg(colors::bg_canvas())
        .rounded(px(6.))
        .p(px(2.))
        .children(
            options
                .iter()
                .copied()
                .enumerate()
                .map(|(index, (title, value))| {
                    let on_select = on_select.clone();
                    Button::new((id, index))
                        .small()
                        .ghost()
                        .label(title)
                        .accessibility_label(format!("{label} · {title}"))
                        .selected(current == value)
                        .toggled(current == value)
                        .on_click(move |_, window, cx| on_select(value, window, cx))
                }),
        )
}

#[derive(IntoElement)]
pub struct AppearancePicker;

impl RenderOnce for AppearancePicker {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let active = design::current();
        let row = |label: &'static str, control: Div| {
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .justify_between()
                .gap_2()
                .child(div().text_color(colors::text_secondary()).child(label))
                .child(control)
        };
        div()
            .flex()
            .flex_col()
            .gap(metrics().gap)
            .text_size(metrics().font)
            .child(row(
                "Appearance",
                segmented(
                    "appearance",
                    "Appearance",
                    active.light,
                    &[("Dark", false), ("Light", true)],
                    |light, _, cx| {
                        design::Appearance {
                            light,
                            ..design::current()
                        }
                        .apply(cx);
                    },
                ),
            ))
            .child(row(
                "Accent",
                segmented(
                    "accent",
                    "Accent",
                    active.accent,
                    &[
                        ("Teal", Accent::Teal),
                        ("Azure", Accent::Azure),
                        ("Plum", Accent::Plum),
                    ],
                    |accent, _, cx| {
                        design::Appearance {
                            accent,
                            ..design::current()
                        }
                        .apply(cx);
                    },
                ),
            ))
            .child(row(
                "Density",
                segmented(
                    "density",
                    "Density",
                    active.density,
                    &[
                        ("Compact", Density::Compact),
                        ("Standard", Density::Standard),
                        ("Roomy", Density::Comfortable),
                    ],
                    |density, _, cx| {
                        design::Appearance {
                            density,
                            ..design::current()
                        }
                        .apply(cx);
                    },
                ),
            ))
            .child(row(
                "Text size",
                segmented(
                    "text-size",
                    "Text size",
                    active.text_size,
                    &[
                        ("100%", TextSize::Standard),
                        ("110%", TextSize::Large),
                        ("125%", TextSize::ExtraLarge),
                    ],
                    |text_size, _, cx| {
                        design::Appearance {
                            text_size,
                            ..design::current()
                        }
                        .apply(cx)
                    },
                ),
            ))
            .child(row(
                "Contrast",
                segmented(
                    "contrast",
                    "Contrast",
                    active.high_contrast,
                    &[("Standard", false), ("High", true)],
                    |high_contrast, _, cx| {
                        design::Appearance {
                            high_contrast,
                            ..design::current()
                        }
                        .apply(cx);
                    },
                ),
            ))
            .child(row(
                "Motion",
                segmented(
                    "motion",
                    "Motion",
                    active.reduce_motion,
                    &[("Standard", false), ("Reduced", true)],
                    |reduce_motion, _, cx| {
                        design::Appearance {
                            reduce_motion,
                            ..design::current()
                        }
                        .apply(cx);
                    },
                ),
            ))
    }
}
