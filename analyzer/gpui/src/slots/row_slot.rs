use gpui::{
    AnyElement, App, ClickEvent, ElementId, Hsla, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::theme::colors;

type RowClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Standardized Zone 2 list row contract enforcing uniform height, left/right alignment,
/// selection border, and match opacity.
#[derive(IntoElement)]
pub struct RowSlot {
    id: ElementId,
    bg: Hsla,
    selected: bool,
    opacity: f32,
    left: AnyElement,
    right: AnyElement,
    on_click: Option<RowClickHandler>,
}

impl RowSlot {
    pub fn new(id: impl Into<ElementId>, left: impl IntoElement, right: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            bg: colors::bg_panel(),
            selected: false,
            opacity: 1.0,
            left: left.into_any_element(),
            right: right.into_any_element(),
            on_click: None,
        }
    }

    pub fn bg(mut self, color: Hsla) -> Self {
        self.bg = color;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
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
            .h(px(28.))
            .whitespace_nowrap()
            .overflow_hidden()
            .px(px(4.))
            .bg(if self.selected {
                colors::accent_blue_dim()
            } else {
                self.bg
            })
            .border_l_2()
            .border_color(if self.selected {
                colors::accent_blue()
            } else {
                gpui::transparent_black()
            })
            .opacity(self.opacity)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.))
            .text_xs()
            .when_some(self.on_click, |el, cb| {
                el.cursor_pointer()
                    .when(!self.selected, |el| {
                        el.hover(|style| style.bg(colors::bg_elevated()))
                    })
                    .on_click(move |ev, window, cx| cb(ev, window, cx))
            })
            .child(self.left)
            .child(self.right)
    }
}
