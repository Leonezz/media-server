//! A virtual tree owns no nodes here. It mounts one item per visible row.
//! Disclosure and selection are separate targets with separate semantics.
use gpui::{
    Div, ElementId, InteractiveElement as _, ParentElement as _, Pixels, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, assets::IconName, div,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{Icon, Sizable as _, tooltip::Tooltip};
use rust_i18n::t;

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

/// A level always advances, including in the narrow Timing inspector.
/// The list scrolls horizontally when the remaining columns no longer fit.
pub fn indent_width(depth: usize, width: Pixels) -> Pixels {
    let step = if width < px(340.) {
        8.
    } else if width < px(530.) {
        12.
    } else {
        16.
    };
    px(step * depth as f32)
}

pub fn indent(depth: usize, width: Pixels) -> Div {
    let step = indent_width(1, width);
    // Align each guide with its parent's disclosure, including the row gap.
    let center = px(4.) + (metrics().icon + px(2.)) * 0.5;
    div()
        .flex_none()
        .w(indent_width(depth, width))
        .h_full()
        .relative()
        .child(
            gpui::canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    for level in 0..depth {
                        let offset = center + step * level as f32;
                        let line = gpui::Bounds::new(
                            bounds.origin + gpui::point(offset, px(0.)),
                            gpui::size(px(1.), bounds.size.height),
                        );
                        window.paint_quad(gpui::fill(line, colors::rule()));
                    }
                },
            )
            .absolute()
            .h_full()
            .w(indent_width(depth, width) + center),
        )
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
            t!("outline_collapse")
        } else {
            t!("outline_expand")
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
    fn deep_children_keep_their_own_column_in_both_outlines() {
        for width in [211., 310., 392., 590., 1200.] {
            let column = |depth| indent_width(depth, px(width));
            assert_eq!(column(0), px(0.));
            for level in 1..=64 {
                assert!(column(level) - column(level - 1) >= px(8.));
            }
        }
    }

    #[test]
    fn long_fields_are_never_abbreviated_or_rounded_to_bytes() {
        assert_eq!(length(861824, 0), "107728 B");
        assert_eq!(length(861825, 0), "861825 b");
        assert_eq!(length(16, 2), "16 b");
        assert_eq!(length(0, 0), "—");
    }
}
