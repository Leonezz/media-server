use std::{collections::HashSet, ops::Range, sync::Arc};

use analyzer_app::{AppCommand, ByteProjection};
use analyzer_core::InspectView;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, ScrollStrategy,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, button::Button, popover::Popover, tooltip::Tooltip,
};
use wire_codec::{BitOrder, BitPos, BitSpan, SyntaxNode};

use crate::{
    components::StatusBadge,
    design::colors,
    presenters::registry::{InspectorPresenter, InspectorRenderContext},
    stores::AppServices,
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
        let projection = ctx.bytes.clone();
        let columns = ctx.columns;
        let ascii = ctx.ascii;
        let total_bytes = projection.source.len();
        let row_count = total_bytes.div_ceil(columns);
        let highlight_bytes = ctx
            .selected_node
            .filter(|node| node.span.effective_bits != 0)
            .map(|node| node.span.byte_range());
        let cursor = ctx.selected_byte;
        if let Some(offset) = ctx.reveal_byte.and_then(|local| {
            projection.to_display(local).or_else(|| {
                projection
                    .display_ranges(highlight_bytes.clone()?)
                    .first()
                    .map(|r| r.start)
            })
        }) {
            ctx.hex_scroll_handle
                .scroll_to_item(offset / columns, ScrollStrategy::Center);
        }
        let summary = match &highlight_bytes {
            Some(field) => projection.describe_field(field.clone()),
            None if ctx.selected_node.is_some() => "Derived value · no stored bytes".to_string(),
            None => format!("{total_bytes} B"),
        };
        let ebsp_set = Arc::new(ctx.ebsp_set.clone());
        let services = ctx.services.clone();
        let mono_font = cx.theme().mono_font_family.clone();

        let bits = ctx.selected_node.filter(|node| {
            (1..=32).contains(&node.span.effective_bits)
                && view.tree.root().is_none_or(|root| root.id != node.id)
        });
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
                    .id("field-byte-count")
                    .role(gpui::Role::Label)
                    .aria_label(summary.clone())
                    .child(summary.clone())
                    .tooltip(move |window, cx| Tooltip::new(summary.clone()).build(window, cx)),
            )
            .when(!ctx.inline_bits && bits.is_some(), |el| {
                let services = ctx.services.clone();
                el.child(
                    Popover::new("field-bits")
                        .anchor(gpui::Anchor::BottomRight)
                        .trigger(
                            Button::new("show-bits")
                                .xsmall()
                                .label("Bits")
                                .tooltip("Inspect individual bits in this field"),
                        )
                        .content(move |_, window, cx| {
                            let tab = services.engine.read(cx).active_tab();
                            let content = tab.inspect_view.as_ref().and_then(|view| {
                                let node = view.tree.get(tab.selection.selected_node_id?)?;
                                if !(1..=32).contains(&node.span.effective_bits) {
                                    return None;
                                }
                                Some(render_bit_magnifier(
                                    view,
                                    &tab.byte_projection(view),
                                    node,
                                    &services,
                                ))
                            });
                            div()
                                .w((window.viewport_size().width - px(68.)).min(px(462.)))
                                .children(content)
                        }),
                )
            })
            .when(columns >= 16 && (ctx.inline_bits || bits.is_none()), |el| {
                el.child(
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
                            colors::field_dim(),
                            colors::text_primary(),
                        ))
                        .when(!ebsp_set.is_empty(), |el| {
                            el.child(legend_chip(
                                "0x03 EBSP",
                                colors::escape_dim(),
                                colors::escape(),
                            ))
                        }),
                )
            });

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
                            let projection = projection.clone();
                            let ebsp_set = ebsp_set.clone();
                            let services = services.clone();
                            move |range, _window, _cx| {
                                range
                                    .map(|row_idx| {
                                        render_hex_row(
                                            row_idx,
                                            &projection,
                                            columns,
                                            ascii,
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
                        .min_w(
                            px(88. + (columns * 22) as f32)
                                * crate::design::current().text_size.factor(),
                        )
                        .size_full(),
                    ),
            )
            .child(legend)
            .when_some(bits.filter(|_| ctx.inline_bits), |el, node| {
                el.child(render_bit_magnifier(view, &ctx.bytes, node, ctx.services))
            })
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

#[allow(clippy::too_many_arguments)]
fn render_hex_row(
    row_idx: usize,
    projection: &ByteProjection,
    columns: usize,
    show_ascii: bool,
    highlight: Option<&Range<usize>>,
    cursor: Option<usize>,
    ebsp_set: &HashSet<u32>,
    services: &AppServices,
) -> impl IntoElement + use<> {
    let start = row_idx * columns;
    let end = (start + columns).min(projection.source.len());
    let bytes = projection
        .source
        .slice_bytes(start..end)
        .unwrap_or_default();

    // Both byte columns must agree on selection, escape priority and address space.
    let cell = |col: usize, ascii: bool| {
        let width = (if ascii { 8. } else { 20. }) * crate::design::current().text_size.factor();
        let slot = div()
            .flex_none()
            .w(px(width))
            .when(!ascii && col == 7 && columns > 8, |el| el.mr_2());
        let Some(&byte) = bytes.get(col) else {
            return slot.into_any_element();
        };
        let index = start + col;
        let absolute = index;
        let local = projection.to_local(index);
        let picked = local.is_some() && local == cursor;
        let (bg, fg) = if local.is_some_and(|i| ebsp_set.contains(&(i as u32))) {
            (colors::escape_dim(), colors::escape())
        } else if picked {
            (colors::field(), colors::bg_canvas())
        } else if local.is_some_and(|i| highlight.is_some_and(|r| r.contains(&i))) {
            (colors::field().opacity(0.36), colors::text_primary())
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
                let command = AppCommand::SelectDisplayByte(absolute);
                svc.dispatch(command, Some(window), cx);
            })
            .child(label)
            .into_any_element()
    };

    // Expose a row at a time rather than sixteen additional tab stops. The
    // active byte is announced separately and keyboard navigation stays local.
    let mut label = format!("Offset 0x{start:X}");
    for (column, byte) in bytes.iter().enumerate() {
        use std::fmt::Write as _;
        let _ = write!(label, " {byte:02X}");
        if cursor.is_some_and(|i| projection.to_local(start + column) == Some(i)) {
            label.push_str(" selected");
        }
    }
    div()
        .id(("hex-row", row_idx))
        .role(gpui::Role::Label)
        .aria_label(label)
        .h(crate::design::metrics().row - px(4.))
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .child(
            div()
                .w(px(72.) * crate::design::current().text_size.factor())
                .flex_none()
                .text_color(colors::text_muted())
                .child(format!("{:08x}:", start)),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(2.))
                .children((0..columns).map(|col| cell(col, false))),
        )
        .when(show_ascii, |el| {
            el.child(
                div()
                    .flex_none()
                    .pl_2()
                    .border_l_1()
                    .border_color(colors::border())
                    .flex()
                    .items_center()
                    .children((0..columns).map(|col| cell(col, true))),
            )
        })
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
    projection: &ByteProjection,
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
                            "{} · {} {} · {order}",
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
                        colors::escape_dim(),
                        colors::escape(),
                    ))
                }),
        )
        .child(
            div()
                .id("inspect-bits")
                .w_full()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(bytes.map(|offset| {
                    let byte = view.raw_bytes[offset];
                    let address = projection
                        .to_display(offset)
                        .map_or_else(|| "—".into(), |a| format!("{a:04x}"));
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
                                .child(format!("{address}:")),
                        )
                        .children((0..8u8).map(|bit| {
                            let address = address.clone();
                            let value = bit_value(byte, bit, span.bit_order);
                            let pos = BitPos::new(offset as u32, bit);
                            let selected = !escape && span.contains_bit(pos);
                            let svc = services.clone();
                            let state = if escape {
                                " · escape byte"
                            } else if selected {
                                " · inside field"
                            } else {
                                ""
                            };
                            let scale = crate::design::current().text_size.factor();
                            gpui::base::Button::new(("wire-bit", offset * 8 + bit as usize))
                                .accessibility_label(format!(
                                    "{} {address} · bit {bit} · value {value}{state}",
                                    projection.domain.label()
                                ))
                                .disabled(escape)
                                .tab_stop(!escape)
                                .w(px(16.) * scale)
                                .h(px(20.) * scale)
                                .rounded_sm()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .bg(if escape {
                                    colors::escape_dim()
                                } else if selected {
                                    colors::field()
                                } else {
                                    colors::bg_elevated()
                                })
                                .text_color(if selected {
                                    colors::bg_canvas()
                                } else if escape {
                                    colors::escape()
                                } else {
                                    colors::text_secondary()
                                })
                                .when(!escape, |el| {
                                    el.cursor_pointer()
                                        .hover(|s| {
                                            s.bg(colors::keyframe())
                                                .text_color(colors::text_primary())
                                        })
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(format!("{address} · bit {bit}"))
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
                                .child(if value == 1 { "1" } else { "0" })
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
}
