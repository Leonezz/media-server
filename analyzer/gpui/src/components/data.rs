//! Slots for evidence: the same facts, source rows, thumbnails and
//! unavailable states are used throughout the native workspace.
use std::sync::Arc;

use gpui::{
    Div, ElementId, FontWeight, Hsla, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, RenderImage, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, assets::IconName, div, img, prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{Icon, Sizable as _};

use super::readout;
use crate::design::{colors, metrics};

pub fn section(label: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .min_h(metrics().row)
        .text_size(metrics().font + px(1.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(div().min_w_0().truncate().child(label.into()))
}

pub fn fact(label: impl Into<SharedString>, value: impl Into<SharedString>) -> impl IntoElement {
    let label = label.into();
    let value = value.into();
    let full = format!("{label} · {value}");
    readout(label.clone(), full.clone())
        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(full.clone()).build(w, cx))
        .flex_none()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .min_h(metrics().row)
        .gap_2()
        .text_size(metrics().small)
        .child(
            div()
                .flex_none()
                .text_color(colors::text_secondary())
                .child(label),
        )
        .child(
            div()
                .min_w_0()
                .text_right()
                .truncate()
                .text_color(colors::text_primary())
                .child(value),
        )
}

pub fn empty(
    icon: IconName,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
) -> Div {
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .p_4()
        .items_center()
        .justify_center()
        .text_center()
        .text_size(metrics().small)
        .text_color(colors::text_secondary())
        .child(
            Icon::new(icon)
                .with_size(metrics().icon + px(4.))
                .text_color(colors::text_muted()),
        )
        .child(
            div()
                .text_size(metrics().font)
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors::text_primary())
                .child(title.into()),
        )
        .child(detail.into())
}

/// Whole-row activation is keyboard accessible and uses the full caption
/// even when the visible text must ellipsize.
pub fn action_row(id: impl Into<ElementId>, label: impl Into<SharedString>) -> gpui::base::Button {
    gpui::base::Button::new(id)
        .accessibility_label(label)
        .tab_stop(true)
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(metrics().gap)
        .px_2()
        .py_2()
        .rounded(px(5.))
        .cursor_pointer()
        .hover(|el| el.bg(colors::bg_surface()))
}

pub fn symbol(name: IconName, ink: Hsla) -> Div {
    div()
        .flex_none()
        .size(metrics().control + px(2.))
        .rounded(px(7.))
        .flex()
        .items_center()
        .justify_center()
        .bg(ink.opacity(0.10))
        .child(Icon::new(name).with_size(metrics().icon).text_color(ink))
}

pub fn label_pair(title: impl Into<SharedString>, subtitle: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .truncate()
                .text_size(metrics().font)
                .font_weight(FontWeight::MEDIUM)
                .child(title.into()),
        )
        .child(
            div()
                .truncate()
                .text_size(metrics().small)
                .text_color(colors::text_secondary())
                .child(subtitle.into()),
        )
}

pub fn hud(label: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .rounded(px(4.))
        .bg(crate::design::ca(0x05080dcc))
        .text_color(gpui::white())
        .text_size(metrics().small)
        .px(px(6.))
        .py(px(2.))
        .child(label.into())
}

pub fn picture(image: Option<Arc<RenderImage>>, placeholder: impl Into<SharedString>) -> Div {
    div()
        .relative()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .bg(colors::screen())
        .text_color(gpui::white().opacity(0.85))
        .text_size(metrics().small)
        .map(|el| match image {
            Some(image) => el.child(img(image).size_full().object_fit(ObjectFit::Contain)),
            None => el.child(div().px_2().min_w_0().truncate().child(placeholder.into())),
        })
}

/// A value with an explicit unit and evidence. Keep the full reading in the
/// tooltip and the accessibility tree even in a very narrow split.
pub fn measurement(
    name: impl Into<SharedString>,
    value: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    ink: Hsla,
) -> gpui::Stateful<Div> {
    let (name, value, detail) = (name.into(), value.into(), detail.into());
    let full = format!("{name} · {value} · {detail}");
    readout(name.clone(), full.clone())
        .tooltip(move |w, cx| gpui_kit::component::tooltip::Tooltip::new(full.clone()).build(w, cx))
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .h(metrics().control)
        .rounded(px(5.))
        .bg(colors::deck())
        .text_size(metrics().small)
        .text_color(colors::text_secondary())
        .child(div().truncate().child(name))
        .child(
            div()
                .flex_none()
                .text_size(metrics().font)
                .text_color(ink)
                .font_weight(FontWeight::SEMIBOLD)
                .child(value),
        )
        .child(div().min_w_0().truncate().child(detail))
}
