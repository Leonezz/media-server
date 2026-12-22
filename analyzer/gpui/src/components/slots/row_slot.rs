use gpui::{
    AnyElement, App, ClickEvent, ElementId, Hsla, InteractiveElement, IntoElement, ParentElement,
    Pixels, RenderOnce, ScrollStrategy, StatefulInteractiveElement as _, Styled,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder, px,
};

use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};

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

/// GPUI stores a pixel offset for a uniform list. A change of row height
/// must retain the position in records, even when that list was hidden.
#[derive(Default)]
pub struct RowScroll {
    handle: UniformListScrollHandle,
    height: Option<Pixels>,
}

impl RowScroll {
    /// The thumb owns a dedicated gutter. The list measures only the remaining
    /// width, so the thumb cannot overlap values or compete with row clicks.
    pub fn scrollbar(id: impl Into<ElementId>, handle: &UniformListScrollHandle) -> gpui::Div {
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(Scrollbar::width())
            .child(
                Scrollbar::vertical(handle)
                    .id(id)
                    .viewport_from_layout()
                    .mode(ScrollbarMode::Always)
                    .styles(|s| {
                        s.track(|t| t.bg(colors::bg_surface()))
                            .thumb(|t| {
                                t.bg(colors::text_muted())
                                    .width(px(6.))
                                    .min_length(px(36.))
                                    .radius(px(5.))
                            })
                            .thumb_hover(|t| {
                                t.bg(colors::accent())
                                    .width(px(8.))
                                    .min_length(px(36.))
                                    .radius(px(5.))
                            })
                            .thumb_active(|t| {
                                t.bg(colors::accent())
                                    .width(px(8.))
                                    .min_length(px(36.))
                                    .radius(px(5.))
                            })
                    }),
            )
    }

    pub fn layout(&mut self, height: Pixels, selected: Option<usize>) -> &UniformListScrollHandle {
        if let Some(old) = self.height.replace(height)
            && old != height
            && old > Pixels::ZERO
        {
            let base = self.handle.0.borrow().base_handle.clone();
            let mut offset = base.offset();
            let (y, reveal) = rescale(offset.y, old, height, base.bounds().size.height, selected);
            offset.y = y;
            base.set_offset(offset);
            // Only follow a selection the user could already see. Browsing a
            // distant part of a capture should survive a text-size change.
            if let Some(row) = reveal {
                self.handle.scroll_to_item(row, ScrollStrategy::Nearest);
            }
        }
        &self.handle
    }
}

fn rescale(
    offset: Pixels,
    old: Pixels,
    new: Pixels,
    viewport: Pixels,
    selected: Option<usize>,
) -> (Pixels, Option<usize>) {
    let top = (-offset).max(Pixels::ZERO);
    let visible = selected.filter(|&row| {
        let y = old * row;
        viewport > Pixels::ZERO && y + old > top && y < top + viewport
    });
    (-(new * (top / old)), visible)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn density_changes_keep_a_visible_selection_and_the_fractional_scroll_position() {
        let offset = px(-24. * 13_479.5);
        let (position, reveal) = rescale(offset, px(24.), px(37.), px(560.), Some(13_497));
        assert_eq!(reveal, Some(13_497));
        assert_eq!(position, px(-37. * 13_479.5));
        let (restored, reveal) = rescale(position, px(37.), px(24.), px(560.), Some(13_497));
        assert_eq!(restored, offset);
        assert_eq!(reveal, None);
    }

    #[test]
    fn manual_scroll_does_not_snap_back_to_an_offscreen_selection() {
        let (position, reveal) = rescale(px(-960.), px(24.), px(28.), px(240.), Some(50));
        assert_eq!((position, reveal), (px(-1120.), None));
        let (position, reveal) = rescale(px(-960.), px(24.), px(28.), px(240.), Some(39));
        assert_eq!((position, reveal), (px(-1120.), None));
        assert_eq!(rescale(px(5.), px(24.), px(28.), px(240.), None).0, px(0.));
    }
}
