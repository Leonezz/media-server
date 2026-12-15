use gpui::{
    AnyElement, App, Hsla, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, StatefulInteractiveElement as _, Styled, Window, div, px,
};
use smallvec::SmallVec;

use crate::design::colors;

/// Compact key=value display chip/row for sticky watched fields and inspector metadata.
#[derive(IntoElement)]
pub struct KeyValueRow {
    label: SharedString,
    value: SharedString,
    accent: Option<Hsla>,
}

impl KeyValueRow {
    pub fn new(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            accent: None,
        }
    }

    pub fn accent(mut self, color: Hsla) -> Self {
        self.accent = Some(color);
        self
    }
}

impl RenderOnce for KeyValueRow {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .px_2()
            .py(px(1.))
            .rounded_sm()
            .bg(colors::bg_surface())
            .border_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .gap_1()
            .text_xs()
            .child(div().text_color(colors::text_muted()).child(self.label))
            .child(
                div()
                    .text_color(self.accent.unwrap_or_else(colors::text_primary))
                    .child(self.value),
            )
    }
}

/// Shared panel header with left title/tabs slot and right controls slot.
#[derive(IntoElement, Default)]
pub struct PanelHeader {
    left: SmallVec<[AnyElement; 4]>,
    right: SmallVec<[AnyElement; 4]>,
    scrollable: bool,
}

impl PanelHeader {
    pub fn new() -> Self {
        Self {
            left: SmallVec::new(),
            right: SmallVec::new(),
            scrollable: false,
        }
    }

    pub fn left(mut self, element: impl IntoElement) -> Self {
        self.left.push(element.into_any_element());
        self
    }

    pub fn scrollable(mut self) -> Self {
        self.scrollable = true;
        self
    }

    pub fn right(mut self, element: impl IntoElement) -> Self {
        self.right.push(element.into_any_element());
        self
    }
}

impl RenderOnce for PanelHeader {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let row = div()
            .h(crate::design::metrics().toolbar)
            .w_full()
            .px_2()
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_between()
            .gap_2();
        let left = div()
            .flex()
            .items_center()
            .gap(crate::design::metrics().gap)
            .children(self.left);
        let right = div().flex().items_center().gap_1().children(self.right);
        if self.scrollable {
            row.id("panel-header-scroll")
                .overflow_x_scroll()
                .flex_none()
                .child(left.flex_none().whitespace_nowrap())
                .child(right.flex_none().whitespace_nowrap())
                .into_any_element()
        } else {
            row.child(left).child(right).into_any_element()
        }
    }
}
