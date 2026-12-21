use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use crate::design::{self, Accent, Appearance, Density, Scheme, TextSize, colors, metrics};
use gpui::{
    App, Div, ElementId, FontWeight, ParentElement, SharedString, Styled, Window, assets::IconName,
    div, prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};
use rust_i18n::t;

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
    // The desktop packages and the in-app mark share one vector source.
    static ICON: LazyLock<Arc<gpui::Image>> = LazyLock::new(|| {
        Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Svg,
            include_bytes!("../../assets/analyzer.svg").to_vec(),
        ))
    });
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(7.))
        .text_size(metrics().font + px(1.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors::text_primary())
        .child(gpui::img(ICON.clone()).size(metrics().icon + px(13.)))
        .when(show_name, |el| el.child("Analyzer"))
}

/// Each action has its own tab stop and announces both the group and choice.
/// Explicit values keep the selection stable when options are reordered.
pub fn segmented<T: Copy + Eq + 'static>(
    id: &'static str,
    label: impl std::fmt::Display,
    current: T,
    options: &[(impl Clone + Into<SharedString>, T)],
    on_select: impl Fn(T, &mut Window, &mut App) + Clone + 'static,
) -> Div {
    control_group().children(
        options
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, (title, value))| {
                let on_select = on_select.clone();
                let title = title.into();
                choice((id, index), current == value)
                    .accessibility_label(format!("{label} · {title}"))
                    .label(title)
                    .on_click(move |_, window, cx| on_select(value, window, cx))
            }),
    )
}

/// The host owns persistence. The component gallery only previews changes.
pub fn appearance_picker(change: fn(Appearance, &mut App)) -> Div {
    let active = design::current();
    let row = |label: Cow<'static, str>, control: Div| {
        div()
            .flex_none()
            .min_h(metrics().toolbar + px(4.))
            .border_b_1()
            .border_color(colors::rule())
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
            t!("appearance_theme"),
            segmented(
                "appearance",
                t!("appearance_theme"),
                active.scheme,
                &[
                    (t!("language_system"), Scheme::System),
                    (t!("appearance_light"), Scheme::Light),
                    (t!("appearance_dark"), Scheme::Dark),
                ],
                move |scheme, _, cx| {
                    change(
                        Appearance {
                            scheme,
                            ..design::current()
                        },
                        cx,
                    )
                },
            ),
        ))
        .child(row(
            t!("appearance_accent"),
            segmented(
                "accent",
                t!("appearance_accent"),
                active.accent,
                &[
                    (t!("appearance_teal"), Accent::Teal),
                    (t!("appearance_blue"), Accent::Azure),
                    (t!("appearance_purple"), Accent::Plum),
                ],
                move |accent, _, cx| {
                    change(
                        Appearance {
                            accent,
                            ..design::current()
                        },
                        cx,
                    )
                },
            ),
        ))
        .child(row(
            t!("appearance_density"),
            segmented(
                "density",
                t!("appearance_density"),
                active.density,
                &[
                    (t!("appearance_compact"), Density::Compact),
                    (t!("appearance_standard"), Density::Standard),
                    (t!("appearance_relaxed"), Density::Comfortable),
                ],
                move |density, _, cx| {
                    change(
                        Appearance {
                            density,
                            ..design::current()
                        },
                        cx,
                    )
                },
            ),
        ))
        .child(row(
            t!("appearance_font"),
            segmented(
                "text-size",
                t!("appearance_font"),
                active.text_size,
                &[
                    ("100%", TextSize::Standard),
                    ("110%", TextSize::Large),
                    ("125%", TextSize::ExtraLarge),
                ],
                move |text_size, _, cx| {
                    change(
                        Appearance {
                            text_size,
                            ..design::current()
                        },
                        cx,
                    )
                },
            ),
        ))
        .child(row(
            t!("appearance_contrast"),
            segmented(
                "contrast",
                t!("appearance_contrast"),
                active.high_contrast,
                &[
                    (t!("appearance_standard"), false),
                    (t!("appearance_high"), true),
                ],
                move |high_contrast, _, cx| {
                    change(
                        Appearance {
                            high_contrast,
                            ..design::current()
                        },
                        cx,
                    )
                },
            ),
        ))
        .child(row(
            t!("appearance_motion"),
            segmented(
                "motion",
                t!("appearance_motion"),
                active.reduce_motion,
                &[
                    (t!("appearance_standard"), false),
                    (t!("appearance_reduced"), true),
                ],
                move |reduce_motion, _, cx| {
                    change(
                        Appearance {
                            reduce_motion,
                            ..design::current()
                        },
                        cx,
                    )
                },
            ),
        ))
}
