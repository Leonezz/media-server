use gpui::{
    App, Hsla, IntoElement, ParentElement, Pixels, RenderOnce, SharedString, Styled, Window, div,
    prelude::FluentBuilder, px,
};

use crate::design::colors;

/// Reusable compact status/category pill for frames, diagnostics, formats, and live state.
#[derive(IntoElement)]
pub struct StatusBadge {
    label: SharedString,
    bg: Hsla,
    fg: Hsla,
    border: Option<Hsla>,
    outlined: bool,
    fixed_w: Option<Pixels>,
}

impl StatusBadge {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            bg: colors::bg_elevated(),
            fg: colors::text_primary(),
            border: None,
            outlined: false,
            fixed_w: None,
        }
    }

    pub fn custom(label: impl Into<SharedString>, bg: Hsla, fg: Hsla) -> Self {
        Self {
            label: label.into(),
            bg,
            fg,
            border: None,
            outlined: false,
            fixed_w: None,
        }
    }

    pub fn fixed_w(mut self, width: Pixels) -> Self {
        self.fixed_w = Some(width);
        self
    }

    pub fn tint(mut self, color: Hsla) -> Self {
        self.fg = color;
        self.bg = color.opacity(0.13);
        self
    }

    pub fn accent(self) -> Self {
        self.tint(colors::accent())
    }
    pub fn keyframe(self) -> Self {
        self.tint(colors::keyframe())
    }
    pub fn audio(self) -> Self {
        self.tint(colors::audio())
    }
    pub fn config(self) -> Self {
        self.tint(colors::config())
    }
    pub fn warn(self) -> Self {
        self.tint(colors::warning())
    }
    pub fn danger(self) -> Self {
        self.tint(colors::danger())
    }
    pub fn muted(self) -> Self {
        self.tint(colors::text_secondary())
    }

    pub fn live(mut self, border_color: Hsla) -> Self {
        self.bg = colors::bg_surface();
        self.fg = border_color;
        self.border = Some(border_color);
        self.outlined = true;
        self
    }
}

impl RenderOnce for StatusBadge {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .px_1()
            .py(px(1.))
            .rounded_sm()
            .bg(self.bg)
            .text_size(crate::design::metrics().small)
            .whitespace_nowrap()
            .flex_none()
            .text_color(self.fg)
            .when_some(self.fixed_w, |el, width| {
                el.w(width)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .flex()
                    .items_center()
                    .justify_center()
            })
            .when(self.outlined, |el| {
                el.px_2()
                    .py(px(2.))
                    .border_1()
                    .border_color(self.border.unwrap_or_else(colors::border))
            })
            .child(self.label)
    }
}
