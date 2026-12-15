use gpui::{
    AnyElement, App, ClickEvent, ElementId, Hsla, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::design::colors;

type RowClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Standardized record list row contract enforcing uniform height, left/right alignment,
/// selection border, and match opacity.
#[derive(IntoElement)]
pub struct RowSlot {
    id: ElementId,
    label: gpui::SharedString,
    expanded: Option<bool>,
    bg: Hsla,
    selected: bool,
    opacity: f32,
    left: AnyElement,
    right: AnyElement,
    on_click: Option<RowClickHandler>,
}

impl RowSlot {
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<gpui::SharedString>,
        left: impl IntoElement,
        right: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            expanded: None,
            bg: colors::bg_panel(),
            selected: false,
            opacity: 1.0,
            left: left.into_any_element(),
            right: right.into_any_element(),
            on_click: None,
        }
    }

    pub fn expanded(mut self, state: Option<bool>) -> Self {
        self.expanded = state;
        self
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
            .role(gpui::Role::ListBoxOption)
            .aria_label(self.label)
            .aria_selected(self.selected)
            .when_some(self.expanded, |el, expanded| el.aria_expanded(expanded))
            .w_full()
            .h(crate::design::metrics().row)
            .whitespace_nowrap()
            .overflow_hidden()
            .px(px(4.))
            .bg(if self.selected {
                colors::selected()
            } else {
                self.bg
            })
            .border_l_2()
            .border_color(if self.selected {
                colors::accent()
            } else {
                gpui::transparent_black()
            })
            .opacity(self.opacity)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.))
            .text_size(crate::design::metrics().small)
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
