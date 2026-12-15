use crate::design::{self, Accent, Density, TextSize, colors, metrics};
use gpui::{
    App, Div, ElementId, FontWeight, IntoElement, ParentElement, RenderOnce, SharedString, Styled,
    Window, assets::IconName, div, prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

/// Keep the kit's focus, keyboard and accessibility semantics. Callers
/// bind commands to the returned button, never to a decorative wrapper.
pub fn action(id: impl Into<ElementId>) -> Button {
    Button::new(id)
        .xsmall()
        .h(metrics().control)
        .px(px(9.))
        .rounded(px(6.))
}

pub fn primary(id: impl Into<ElementId>) -> Button {
    action(id).primary()
}

pub fn tool(id: impl Into<ElementId>) -> Button {
    action(id).ghost().px(px(7.))
}

/// Give a compact icon the whole control square. A kit button without a
/// caption has a different intrinsic width, so retaining the text padding
/// can clip the glyph even when the outer button fits.
pub fn toolbar_icon(
    button: Button,
    icon: IconName,
    caption: impl Into<SharedString>,
    compact: bool,
) -> Button {
    let caption = caption.into();
    let button = button.icon(icon).accessibility_label(caption.clone());
    if compact {
        button.w(metrics().control).px_0().tooltip(caption)
    } else {
        button.label(caption)
    }
}

pub fn icon_button(
    id: impl Into<ElementId>,
    icon: IconName,
    label: impl Into<SharedString>,
) -> Button {
    toolbar_icon(tool(id), icon, label, true)
}

pub fn toggle(button: Button, active: bool) -> Button {
    button.selected(active).toggled(active).when(active, |b| {
        b.bg(colors::selected()).text_color(colors::accent())
    })
}

/// For toolbar groups with independently composed icons, labels or menus.
pub fn control_group() -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(1.))
        .bg(colors::bg_canvas())
        .rounded(px(7.))
        .p(px(2.))
}

pub fn choice(id: impl Into<ElementId>, active: bool) -> Button {
    tool(id)
        .h(metrics().row - px(4.))
        .px(px(9.))
        .rounded(px(5.))
        .selected(active)
        .toggled(active)
        .map(|button| {
            if active {
                button
                    .bg(colors::choice())
                    .text_color(colors::text_primary())
                    .font_weight(FontWeight::MEDIUM)
                    .shadow_xs()
            } else {
                button.text_color(colors::text_secondary())
            }
        })
}

pub fn keycap(key: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .px(px(5.))
        .min_w(px(18.))
        .text_center()
        .bg(colors::bg_panel())
        .border_1()
        .border_color(colors::border())
        .rounded(px(4.))
        .text_size(metrics().small)
        .line_height(metrics().small + px(5.))
        .text_color(colors::text_secondary())
        .child(key.into())
}

pub fn divider() -> Div {
    div()
        .flex_none()
        .mx(px(3.))
        .w(px(1.))
        .h(metrics().row - px(10.))
        .bg(colors::border())
}

pub fn brand(show_name: bool) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(7.))
        .text_size(metrics().font + px(1.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors::text_primary())
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(metrics().icon + px(8.))
                .bg(colors::accent())
                .rounded(px(7.))
                .child(
                    Icon::new(IconName::Aperture)
                        .with_size(metrics().icon + px(1.))
                        .text_color(colors::on_accent()),
                ),
        )
        .when(show_name, |el| el.child("Analyzer"))
}

/// Each action has its own tab stop and announces both the group and choice.
/// Explicit values keep the selection stable when options are reordered.
pub fn segmented<T: Copy + Eq + 'static>(
    id: &'static str,
    label: &'static str,
    current: T,
    options: &[(&'static str, T)],
    on_select: impl Fn(T, &mut Window, &mut App) + Clone + 'static,
) -> Div {
    control_group().children(
        options
            .iter()
            .copied()
            .enumerate()
            .map(|(index, (title, value))| {
                let on_select = on_select.clone();
                choice((id, index), current == value)
                    .label(title)
                    .accessibility_label(format!("{label} · {title}"))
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
                "外观",
                segmented(
                    "appearance",
                    "外观",
                    active.light,
                    &[("深色", false), ("浅色", true)],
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
                "强调色",
                segmented(
                    "accent",
                    "强调色",
                    active.accent,
                    &[
                        ("青绿", Accent::Teal),
                        ("蓝色", Accent::Azure),
                        ("紫色", Accent::Plum),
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
                "密度",
                segmented(
                    "density",
                    "密度",
                    active.density,
                    &[
                        ("紧凑", Density::Compact),
                        ("标准", Density::Standard),
                        ("宽松", Density::Comfortable),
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
                "字号",
                segmented(
                    "text-size",
                    "字号",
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
                "对比度",
                segmented(
                    "contrast",
                    "对比度",
                    active.high_contrast,
                    &[("标准", false), ("增强", true)],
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
                "动效",
                segmented(
                    "motion",
                    "动效",
                    active.reduce_motion,
                    &[("标准", false), ("减少", true)],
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
