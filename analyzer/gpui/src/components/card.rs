use crate::design::{colors, metrics};
use gpui::{
    App, Div, ElementId, FontWeight, InteractiveElement as _, IntoElement, ParentElement,
    RenderOnce, SharedString, Stateful, StatefulInteractiveElement as _, Styled, Window, div, px,
};

/// Expose an entire value and its unit to assistive technology, even when the
/// visible label and number live in different elements or are truncated.
pub fn readout(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div().id(id).role(gpui::Role::Label).aria_label(label)
}

/// A non-modal explanation that stays with the current selection.
pub fn guide_note(title: impl Into<SharedString>, body: String) -> Stateful<Div> {
    let title = title.into();
    readout("context-note", format!("{title} · {body}"))
        .w_full()
        .flex_none()
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .py_2()
        .text_size(metrics().font)
        .bg(colors::accent_dim())
        .border_b_1()
        .border_color(colors::border())
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors::accent())
                .child(title),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .text_color(colors::text_primary())
                .child(body),
        )
}

pub fn heading(label: impl Into<gpui::SharedString>) -> Div {
    div()
        .text_size(metrics().font + px(1.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors::text_primary())
        .child(label.into())
}

pub fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .rounded(px(6.))
        .border_1()
        .border_color(colors::border())
        .bg(colors::bg_panel())
        .overflow_hidden()
}

pub fn card_title(label: impl Into<gpui::SharedString>) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .px_4()
        .h(metrics().toolbar + px(4.))
        .flex_none()
        .border_b_1()
        .border_color(colors::border())
        .child(heading(label))
}

/// A label with a measured value. Callers supply the unit or missing-data text.
#[derive(IntoElement)]
pub struct MetricCard {
    label: SharedString,
    value: SharedString,
}

impl MetricCard {
    pub fn new(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }
}
impl RenderOnce for MetricCard {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        readout(
            self.label.clone(),
            format!("{} · {}", self.label, self.value),
        )
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(metrics().small)
                .text_color(colors::text_muted())
                .child(self.label),
        )
        .child(
            div()
                .truncate()
                .text_size(metrics().font + px(4.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors::text_primary())
                .child(self.value),
        )
    }
}
