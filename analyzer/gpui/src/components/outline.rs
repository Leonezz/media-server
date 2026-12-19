//! A virtual tree owns no nodes here. It mounts one item per visible row.
//! Disclosure and selection are separate targets with separate semantics.
use analyzer_app::tr;
use gpui::{
    Div, ElementId, InteractiveElement as _, ParentElement as _, Pixels, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, assets::IconName, div,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{Icon, Sizable as _, tooltip::Tooltip};

use crate::design::{colors, metrics};

pub fn item(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    depth: usize,
    expanded: Option<bool>,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .role(gpui::Role::TreeItem)
        .aria_label(label.clone())
        .aria_selected(selected)
        .aria_level(depth + 1)
        .when_some(expanded, |row, state| row.aria_expanded(state))
        .tooltip(move |w, cx| Tooltip::new(label.clone()).build(w, cx))
        .w_full()
        .h(metrics().row)
        .px(px(5.))
        .border_l_2()
        .border_color(if selected {
            colors::accent()
        } else {
            gpui::transparent_black()
        })
        .bg(if selected {
            colors::selected()
        } else {
            colors::bg_panel()
        })
        .when(!selected, |el| {
            el.hover(|style| style.bg(colors::bg_surface()))
        })
        .flex()
        .items_center()
        .gap(px(4.))
        .text_size(metrics().small)
        .cursor_pointer()
        .whitespace_nowrap()
        .overflow_hidden()
}

pub fn indent(depth: usize, width: Pixels) -> Div {
    let (max, step) = if width < px(340.) {
        (4, 6.)
    } else if width < px(530.) {
        (6, 10.)
    } else {
        (10, 13.)
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .h_full()
        .children((0..depth.min(max)).map(|_| {
            div()
                .w(px(step))
                .h_full()
                .border_r_1()
                .border_color(colors::rule())
        }))
}

/// Draw the elbow independently of a font's box drawing glyphs.
pub fn branch(last: bool) -> Div {
    let half = metrics().row * 0.5;
    div()
        .h_full()
        .flex_none()
        .ml(px(7.))
        .w(metrics().icon * 0.65)
        .border_l_1()
        .border_color(if last {
            gpui::transparent_black()
        } else {
            colors::rule()
        })
        .child(
            div()
                .h(half)
                .w_full()
                .ml(-px(1.))
                .border_b_1()
                .when(last, |line| line.border_l_1())
                .border_color(colors::rule()),
        )
}

pub fn disclosure(id: impl Into<ElementId>, expanded: bool) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_expanded(expanded)
        .aria_label(if expanded {
            tr!(outline_collapse)
        } else {
            tr!(outline_expand)
        })
        .flex_none()
        .size(metrics().icon + px(2.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .text_color(colors::text_secondary())
        .hover(|el| el.bg(colors::bg_elevated()))
        .cursor_pointer()
        .child(
            Icon::new(if expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .with_size(metrics().icon - px(2.)),
        )
}

/// Preserve exact bit counts for unaligned fields. Aligned payloads are
/// easier to compare with a hex selection in bytes.
pub fn length(bits: usize, start_bit: u8) -> String {
    if bits == 0 {
        "—".to_owned()
    } else if start_bit == 0 && bits.is_multiple_of(8) {
        format!("{} B", bits / 8)
    } else {
        format!("{bits} b")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn long_fields_are_never_abbreviated_or_rounded_to_bytes() {
        assert_eq!(length(861824, 0), "107728 B");
        assert_eq!(length(861825, 0), "861825 b");
        assert_eq!(length(16, 2), "16 b");
        assert_eq!(length(0, 0), "—");
    }
}
