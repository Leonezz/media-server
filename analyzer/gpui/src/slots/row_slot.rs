use gpui::{
    AnyElement, App, ClickEvent, ElementId, Hsla, InteractiveElement, IntoElement, ParentElement,
    Pixels, RenderOnce, StatefulInteractiveElement as _, Styled, Window, div,
    prelude::FluentBuilder, px,
};
use smallvec::SmallVec;

use crate::theme::colors;

type RowClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Standardized Zone 2 list row contract enforcing left/right header alignment, optional drill-down
/// sub-rows (e.g. SubUnits / Packets pills), selection border, and match opacity.
#[derive(IntoElement)]
pub struct RowSlot {
    id: ElementId,
    bg: Hsla,
    border_color: Hsla,
    opacity: f32,
    pad_y: Pixels,
    left: AnyElement,
    right: AnyElement,
    extra_rows: SmallVec<[AnyElement; 2]>,
    on_click: Option<RowClickHandler>,
}

impl RowSlot {
    pub fn new(id: impl Into<ElementId>, left: impl IntoElement, right: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            bg: colors::bg_panel(),
            border_color: colors::border(),
            opacity: 1.0,
            pad_y: px(5.),
            left: left.into_any_element(),
            right: right.into_any_element(),
            extra_rows: SmallVec::new(),
            on_click: None,
        }
    }

    pub fn bg(mut self, color: Hsla) -> Self {
        self.bg = color;
        self
    }

    pub fn border_color(mut self, color: Hsla) -> Self {
        self.border_color = color;
        self
    }

    pub fn opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }

    pub fn pad_y(mut self, pad_y: Pixels) -> Self {
        self.pad_y = pad_y;
        self
    }

    pub fn extra_row(mut self, row: impl IntoElement) -> Self {
        self.extra_rows.push(row.into_any_element());
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for RowSlot {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .id(self.id)
            .w_full()
            .mb(px(2.))
            .px_2()
            .py(self.pad_y)
            .rounded_sm()
            .bg(self.bg)
            .border_1()
            .border_color(self.border_color)
            .opacity(self.opacity)
            .flex()
            .flex_col()
            .gap_1()
            .when_some(self.on_click, |el, cb| {
                el.cursor_pointer()
                    .on_click(move |ev, window, cx| cb(ev, window, cx))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(self.left)
                    .child(self.right),
            )
            .children(self.extra_rows)
    }
}
