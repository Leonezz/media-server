use std::{collections::HashSet, ops::Range, sync::Arc};

use analyzer_app::AppCommand;
use analyzer_core::{ByteSource, InspectView};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, ScrollStrategy,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::{ActiveTheme as _, tooltip::Tooltip};
use wire_codec::{BitOrder, BitPos, BitSpan, SyntaxNode};

use crate::{
    components::StatusBadge,
    presenters::registry::{InspectorPresenter, InspectorRenderContext},
    stores::AppServices,
    theme::colors,
};

pub struct HexAsciiPresenter;

impl InspectorPresenter for HexAsciiPresenter {
    fn key(&self) -> &'static str {
        "hex_ascii"
    }

    fn render(
        &self,
        ctx: &InspectorRenderContext<'_>,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let view = ctx.view;
        let display_source = ctx.display_source.clone();
        let display_base = ctx.display_base;
        let layer_range = ctx.layer_local_range.clone();
        let total_bytes = display_source.len();
        let row_count = total_bytes.div_ceil(16);
        let highlight_bytes = ctx.selected_node.map(|node| node.span.byte_range());
        let cursor = ctx.selected_byte;
        if let Some(offset) = ctx.reveal_byte.filter(|&off| off < layer_range.len()) {
            ctx.hex_scroll_handle
                .scroll_to_item((layer_range.start + offset) / 16, ScrollStrategy::Center);
        }
        let summary = match cursor {
            Some(offset) => format!(
                "0x{:06x} · {} B field",
                ctx.base_addr + offset,
                highlight_bytes.as_ref().map_or(0, Range::len)
            ),
            None => format!("{total_bytes} B · {} B layer", layer_range.len()),
        };
        let ebsp_set = Arc::new(ctx.ebsp_set.clone());
        let services = ctx.services.clone();
        let mono_font = cx.theme().mono_font_family.clone();

        let legend = div()
            .w_full()
            .px_2()
            .py(px(3.))
            .bg(colors::bg_surface())
            .border_t_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_between()
            .text_xs()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(colors::text_muted())
                    .child(summary),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(legend_chip(
                        "Stream",
                        colors::bg_canvas(),
                        colors::text_muted(),
                    ))
                    .child(legend_chip(
                        "Layer",
                        colors::bg_surface(),
                        colors::text_secondary(),
                    ))
                    .child(legend_chip(
                        "Field",
                        colors::accent_blue_dim(),
                        colors::text_primary(),
                    ))
                    .when(!ebsp_set.is_empty(), |el| {
                        el.child(legend_chip(
                            "0x03 EBSP",
                            colors::ebsp_purple_dim(),
                            colors::ebsp_purple(),
                        ))
                    }),
            );

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .font_family(mono_font)
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .id("hex-horizontal")
                    .overflow_x_scroll()
                    .bg(colors::bg_canvas())
                    .px_2()
                    .py_1()
                    .child(
                        uniform_list("hex-ascii-virtual", row_count, {
                            let display_source = display_source.clone();
                            let ebsp_set = ebsp_set.clone();
                            let services = services.clone();
                            move |range, _window, _cx| {
                                range
                                    .map(|row_idx| {
                                        render_hex_row(
                                            row_idx,
                                            &display_source,
                                            display_base,
                                            &layer_range,
                                            highlight_bytes.as_ref(),
                                            cursor,
                                            &ebsp_set,
                                            &services,
                                        )
                                        .into_any_element()
                                    })
                                    .collect()
                            }
                        })
                        .track_scroll(ctx.hex_scroll_handle)
                        .min_w(px(598.))
                        .size_full(),
                    ),
            )
            .child(legend)
            .when_some(
                ctx.selected_node.filter(|node| {
                    node.span.effective_bits <= 32
                        && node.span.effective_bits > 0
                        && view.tree.root().is_none_or(|root| root.id != node.id)
                }),
                |el, node| {
                    el.child(render_bit_magnifier(
                        view,
                        ctx.base_addr,
                        node,
                        ctx.services,
                    ))
                },
            )
            .into_any_element()
    }
}

fn legend_chip(label: &'static str, bg: gpui::Hsla, fg: gpui::Hsla) -> impl IntoElement {
    div()
        .px_1()
        .rounded_sm()
        .bg(bg)
        .border_1()
        .border_color(colors::border())
        .text_color(fg)
        .child(label)
}

fn layer_local_offset(b_idx: usize, layer_range: &std::ops::Range<usize>) -> Option<usize> {
    (b_idx >= layer_range.start && b_idx < layer_range.end).then(|| b_idx - layer_range.start)
}

#[allow(clippy::too_many_arguments)]
fn render_hex_row(
    row_idx: usize,
    display_source: &ByteSource,
    display_base: usize,
    layer_range: &Range<usize>,
    highlight: Option<&Range<usize>>,
    cursor: Option<usize>,
    ebsp_set: &HashSet<u32>,
    services: &AppServices,
) -> impl IntoElement + use<> {
    let start = row_idx * 16;
    let end = (start + 16).min(display_source.len());
    let bytes = display_source.slice_bytes(start..end).unwrap_or_default();

    // Both byte columns must agree on selection, escape priority and address space.
    let cell = |col: usize, ascii: bool| {
        let width = if ascii { 8. } else { 20. };
        let slot = div()
            .flex_none()
            .w(px(width))
            .when(!ascii && col == 7, |el| el.mr_2());
        let Some(&byte) = bytes.get(col) else {
            return slot.into_any_element();
        };
        let index = start + col;
        let absolute = display_base + index;
        let local = layer_local_offset(index, layer_range);
        let picked = local.is_some() && local == cursor;
        let (bg, fg) = if local.is_some_and(|i| ebsp_set.contains(&(i as u32))) {
            (colors::ebsp_purple_dim(), colors::ebsp_purple())
        } else if picked {
            (colors::accent_blue(), colors::text_primary())
        } else if local.is_some_and(|i| highlight.is_some_and(|r| r.contains(&i))) {
            (colors::accent_blue_dim(), colors::text_primary())
        } else if local.is_some() {
            (colors::bg_surface(), colors::text_secondary())
        } else {
            (colors::bg_canvas(), colors::text_muted())
        };
        let label = if ascii {
            if byte.is_ascii_graphic() || byte == b' ' {
                (byte as char).to_string()
            } else {
                ".".to_owned()
            }
        } else {
            format!("{byte:02x}")
        };
        let svc = services.clone();
        slot.id((if ascii { "asc-b" } else { "hex-b" }, index))
            .text_center()
            .when(!ascii, |el| el.rounded_sm())
            .bg(bg)
            .text_color(fg)
            .when(picked, |el| el.underline())
            .hover(|style| {
                style
                    .bg(colors::bg_elevated())
                    .text_color(colors::text_primary())
            })
            .cursor_pointer()
            .tooltip(move |window, cx| {
                Tooltip::new(format!("0x{absolute:06x} · {byte:02X} · {byte:08b}"))
                    .build(window, cx)
            })
            .on_click(move |_, window, cx| {
                let command = match local {
                    Some(offset) => AppCommand::SelectByteOffset(offset),
                    None => AppCommand::SelectStreamByteOffset(absolute),
                };
                svc.dispatch(command, Some(window), cx);
            })
            .child(label)
            .into_any_element()
    };

    div()
        .h(px(20.))
        .w_full()
        .flex()
        .items_center()
        .gap_3()
        .text_xs()
        .child(
            div()
                .w(px(72.))
                .flex_none()
                .text_color(colors::text_muted())
                .child(format!("{:08x}:", display_base + start)),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(2.))
                .children((0..16).map(|col| cell(col, false))),
        )
        .child(
            div()
                .flex_none()
                .pl_2()
                .border_l_1()
                .border_color(colors::border())
                .flex()
                .items_center()
                .children((0..16).map(|col| cell(col, true))),
        )
}

fn magnifier_bytes(span: BitSpan, length: usize) -> Range<usize> {
    // Unaligned fields can span a fifth byte, plus any skipped EBSP bytes.
    let physical = span.byte_range();
    let end = physical.end.min(length);
    physical.start.min(end)..end
}

fn bit_value(byte: u8, index: u8, order: BitOrder) -> u8 {
    let shift = match order {
        BitOrder::Msb0 => 7 - index,
        BitOrder::Lsb0 => index,
    };
    (byte >> shift) & 1
}

fn render_bit_magnifier(
    view: &InspectView,
    base_addr: usize,
    node: &SyntaxNode,
    services: &AppServices,
) -> impl IntoElement + use<> {
    let span = node.span;
    let bytes = magnifier_bytes(span, view.raw_bytes.len());
    let order = match span.bit_order {
        BitOrder::Msb0 => "MSB first",
        BitOrder::Lsb0 => "LSB first",
    };
    div()
        .w_full()
        .flex_none()
        .px_2()
        .py_1()
        .bg(colors::bg_surface())
        .border_t_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_xs()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(colors::text_secondary())
                        .child(format!(
                            "{} · {} {} · {order} · Click a bit to inspect",
                            node.display_name(),
                            span.effective_bits,
                            if span.effective_bits == 1 {
                                "bit"
                            } else {
                                "bits"
                            },
                        )),
                )
                .when(span.has_emulation_prevention(), |el| {
                    el.child(StatusBadge::custom(
                        "0x03 EBSP",
                        colors::ebsp_purple_dim(),
                        colors::ebsp_purple(),
                    ))
                }),
        )
        .child(
            div()
                .id("inspect-bits")
                .w_full()
                .flex()
                .overflow_x_scroll()
                .gap_2()
                .children(bytes.map(|offset| {
                    let byte = view.raw_bytes[offset];
                    let address = base_addr + offset;
                    let escape = view
                        .tree
                        .ebsp_escapes
                        .binary_search(&(offset as u32))
                        .is_ok();
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_muted())
                                .mr_1()
                                .child(format!("{address:04x}:")),
                        )
                        .children((0..8u8).map(|bit| {
                            let pos = BitPos::new(offset as u32, bit);
                            let selected = !escape && span.contains_bit(pos);
                            let svc = services.clone();
                            div()
                                .id(("wire-bit", offset * 8 + bit as usize))
                                .w(px(15.))
                                .h(px(19.))
                                .rounded_sm()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .bg(if escape {
                                    colors::ebsp_purple_dim()
                                } else if selected {
                                    colors::accent_blue()
                                } else {
                                    colors::bg_elevated()
                                })
                                .text_color(if selected {
                                    colors::text_primary()
                                } else if escape {
                                    colors::ebsp_purple()
                                } else {
                                    colors::text_secondary()
                                })
                                .when(!escape, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| {
                                            s.bg(colors::keyframe_indigo())
                                                .text_color(colors::text_primary())
                                        })
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(format!("0x{address:06x} · bit {bit}"))
                                                .build(window, cx)
                                        })
                                        .on_click(move |_, window, cx| {
                                            svc.dispatch(
                                                AppCommand::SelectBit(pos),
                                                Some(window),
                                                cx,
                                            )
                                        })
                                })
                                .child(if bit_value(byte, bit, span.bit_order) == 1 {
                                    "1"
                                } else {
                                    "0"
                                })
                        }))
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnifier_honors_reader_order_and_physical_span() {
        assert_eq!(bit_value(0x80, 0, BitOrder::Msb0), 1);
        assert_eq!(bit_value(0x80, 0, BitOrder::Lsb0), 0);
        assert_eq!(bit_value(0x80, 7, BitOrder::Lsb0), 1);
        let mut span = BitSpan {
            start: BitPos::new(2, 3),
            end: BitPos::new(6, 3),
            effective_bits: 32,
            bit_order: BitOrder::Msb0,
        };
        assert_eq!(magnifier_bytes(span, 10), 2..7);
        span.end.byte += 1; // Includes a physical 0x03 escape.
        assert_eq!(magnifier_bytes(span, 10), 2..8);
        assert_eq!(magnifier_bytes(span, 5), 2..5);
        assert_eq!(magnifier_bytes(span, 1), 1..1);
    }

    #[test]
    fn layer_local_offset_handles_outer_bytes_without_underflow() {
        let layer_range = 16..32;
        assert_eq!(layer_local_offset(0, &layer_range), None);
        assert_eq!(layer_local_offset(15, &layer_range), None);
        assert_eq!(layer_local_offset(16, &layer_range), Some(0));
        assert_eq!(layer_local_offset(31, &layer_range), Some(15));
        assert_eq!(layer_local_offset(32, &layer_range), None);
    }
}
