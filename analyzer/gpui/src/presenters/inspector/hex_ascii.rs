use std::borrow::Cow;
use std::ops::Range;

use analyzer_app::{AppCommand, ByteProjection};
use analyzer_core::InspectView;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, ScrollStrategy,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, button::Button, popover::Popover, tooltip::Tooltip,
};
use rust_i18n::t;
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
        window: &mut Window,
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
        let slices = highlight_bytes
            .as_ref()
            .map(|range| projection.display_ranges(range.clone()))
            .unwrap_or_default();
        let summary = match &highlight_bytes {
            Some(_) if slices.is_empty() => {
                t!("hex_unmapped", domain = projection.domain.label()).into_owned()
            }
            Some(field) => projection.describe_field(field.clone()),
            None if ctx
                .selected_node
                .is_some_and(|n| n.coding == wire_codec::BitCoding::Arithmetic) =>
            {
                t!("bitstream_arithmetic").into_owned()
            }
            None if ctx.selected_node.is_some() => t!("hex_derived").into_owned(),
            None => format!("{total_bytes} B"),
        };
        let m = crate::design::metrics();
        let show_columns = room_for_ruler(ctx.pane_height, m.row, m.toolbar, slices.len() > 1);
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
                                .label(t!("hex_bits"))
                                .tooltip(t!("hex_bits_hint")),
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
                            t!("hex_stream"),
                            colors::bg_panel(),
                            colors::text_muted(),
                        ))
                        .child(legend_chip(
                            t!("hex_structure"),
                            colors::bg_surface(),
                            colors::text_secondary(),
                        ))
                        .child(legend_chip(
                            t!("hex_field"),
                            colors::field_dim(),
                            colors::text_primary(),
                        ))
                        .when(!view.tree.ebsp_escapes.is_empty(), |el| {
                            el.child(legend_chip(
                                "0x03 EBSP".into(),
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
            .when(slices.len() > 1, |el| {
                el.child(fragment_bar(
                    &slices,
                    cursor.and_then(|i| projection.to_display(i)),
                    columns < 16,
                    &services,
                    window,
                    cx,
                ))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .id("hex-horizontal")
                    .overflow_x_scroll()
                    .bg(colors::bg_panel())
                    .px_2()
                    .flex()
                    .flex_col()
                    .when(show_columns, |el| el.child(column_ruler(columns, ascii)))
                    .child(
                        uniform_list("hex-ascii-virtual", row_count, {
                            let projection = projection.clone();
                            let view = view.clone();
                            let services = services.clone();
                            move |range, _window, _cx| {
                                #[cfg(feature = "diagnostics")]
                                let _batch = tracing::trace_span!(
                                    target: "analyzer::perf", "Hex rows",
                                    first = range.start, rows = range.len(), columns,
                                    bytes = range.end.saturating_mul(columns).min(total_bytes)
                                        .saturating_sub(range.start.saturating_mul(columns)),
                                )
                                .entered();
                                range
                                    .map(|row_idx| {
                                        render_hex_row(
                                            row_idx,
                                            &projection,
                                            columns,
                                            ascii,
                                            highlight_bytes.as_ref(),
                                            cursor,
                                            &view.tree.ebsp_escapes,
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
                        .w_full()
                        .flex_1()
                        .min_h_0(),
                    ),
            )
            .child(legend)
            .when_some(bits.filter(|_| ctx.inline_bits), |el, node| {
                el.child(render_bit_magnifier(view, &ctx.bytes, node, ctx.services))
            })
            .into_any_element()
    }
}

/// Always keep absolute row offsets, byte selection and the bit tool. In
/// short panes give at least three data rows priority over the column guide.
fn room_for_ruler(
    height: gpui::Pixels,
    row: gpui::Pixels,
    toolbar: gpui::Pixels,
    split: bool,
) -> bool {
    let tools = if split { toolbar * 2. } else { toolbar };
    height >= tools + row * 5.
}

const FRAGMENTS_PER_PAGE: usize = 4;

fn fragment_range(count: usize, page: usize) -> Range<usize> {
    let last_page = count.saturating_sub(1) / FRAGMENTS_PER_PAGE;
    let first = page.min(last_page) * FRAGMENTS_PER_PAGE;
    first..first.saturating_add(FRAGMENTS_PER_PAGE).min(count)
}

fn fragment_page(ranges: &[Range<usize>], cursor: Option<usize>) -> usize {
    cursor
        .and_then(|offset| {
            let i = ranges.partition_point(|r| r.end <= offset);
            ranges
                .get(i)
                .filter(|r| r.contains(&offset))
                .map(|_| i / FRAGMENTS_PER_PAGE)
        })
        .unwrap_or_default()
}

/// Address the displayed byte, not the ordinal within an assembled field.
/// A boundary button selects the actual intervening HTTP framing.
fn fragment_bar(
    ranges: &[Range<usize>],
    cursor: Option<usize>,
    compact: bool,
    services: &AppServices,
    window: &mut Window,
    cx: &mut App,
) -> gpui::Stateful<gpui::Div> {
    // Browsing the ranges of a composite field must not select a child.
    // Reset to the actual cursor when the field or address domain changes.
    let key = format!(
        "range-page-{}-{}-{}-{cursor:?}",
        ranges[0].start,
        ranges[ranges.len() - 1].end,
        ranges.len()
    );
    let page = window.use_keyed_state(key, cx, |_, _| fragment_page(ranges, cursor));
    let Range { start: first, end } = fragment_range(ranges.len(), *page.read(cx));
    let mut bar = div()
        .id("wire-fragments")
        .w_full()
        .flex_none()
        .overflow_x_scroll()
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(colors::border())
        .text_size(crate::design::metrics().small)
        .whitespace_nowrap()
        .when(!compact || ranges.len() > FRAGMENTS_PER_PAGE, |el| {
            el.child(
                div()
                    .flex_none()
                    .text_color(colors::text_secondary())
                    .child(t!("hex_segments", count = ranges.len()).into_owned()),
            )
        });
    if ranges.len() > FRAGMENTS_PER_PAGE {
        use gpui::assets::IconName;
        use gpui_kit::component::Disableable as _;
        let last_page = (ranges.len() - 1) / FRAGMENTS_PER_PAGE;
        let button = |forward: bool| {
            let page = page.clone();
            let (icon, name, off) = if forward {
                (IconName::ChevronRight, t!("hex_next"), end == ranges.len())
            } else {
                (IconName::ChevronLeft, t!("hex_previous"), first == 0)
            };
            crate::components::icon_button(("more-segments", usize::from(forward)), icon, name)
                .disabled(off)
                .on_click(move |_, _, cx| {
                    page.update(cx, |page, cx| {
                        *page = if forward {
                            page.saturating_add(1).min(last_page)
                        } else {
                            (*page).min(last_page).saturating_sub(1)
                        };
                        cx.notify();
                    })
                })
        };
        bar = bar
            .child(button(false))
            .child(format!("{}–{end}", first + 1))
            .child(button(true));
    }
    for (i, range) in ranges.iter().enumerate().take(end).skip(first) {
        if let Some(prev) = i.checked_sub(1).map(|j| &ranges[j])
            && prev.end < range.start
        {
            let gap = prev.end;
            let svc = services.clone();
            bar = bar.child(
                crate::components::tool(("fragment-gap", i))
                    .flex_none()
                    .when(compact, |b| b.px(px(3.)))
                    .label(t!("hex_gap", bytes = range.start - gap).into_owned())
                    .tooltip(t!("hex_inspect_gap", offset = gap : {:X}).into_owned())
                    .on_click(move |_, w, cx| {
                        svc.dispatch(AppCommand::SelectDisplayByte(gap), Some(w), cx)
                    }),
            );
        }
        let offset = range.start;
        let svc = services.clone();
        bar = bar.child(
            crate::components::tool(("fragment-part", i))
                .flex_none()
                .when(compact, |b| b.px(px(4.)))
                .text_color(colors::field())
                .bg(colors::field_dim())
                .when(cursor.is_some_and(|p| range.contains(&p)), |b| {
                    b.bg(colors::field()).text_color(colors::bg_panel())
                })
                .label(format!("0x{offset:X} · {} B", range.len()))
                .tooltip(t!("hex_segment", start = offset : {:X}, segment = i + 1, end = range.end - 1 : {:X}).into_owned())
                .on_click(move |_, w, cx| {
                    svc.dispatch(AppCommand::SelectDisplayByte(offset), Some(w), cx)
                }),
        );
    }
    bar
}

fn column(index: usize, count: usize, ascii: bool) -> gpui::Div {
    let width = (if ascii { 8. } else { 20. }) * crate::design::current().text_size.factor();
    div()
        .flex_none()
        .w(px(width))
        .when(!ascii && index == 7 && count > 8, |el| el.mr_2())
}

fn column_ruler(count: usize, ascii: bool) -> gpui::Div {
    let scale = crate::design::current().text_size.factor();
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .h(crate::design::metrics().row - px(3.))
        .border_b_1()
        .border_color(colors::rule())
        .text_size(crate::design::metrics().small)
        .text_color(colors::text_muted())
        .child(div().w(px(72.) * scale).flex_none().child(t!("hex_offset")))
        .child(
            div()
                .flex_none()
                .flex()
                .gap(px(2.))
                .children((0..count).map(|i| {
                    column(i, count, false)
                        .text_center()
                        .child(format!("{i:02X}"))
                })),
        )
        .when(ascii, |el| {
            el.child(
                div()
                    .flex_none()
                    .pl_2()
                    .border_l_1()
                    .border_color(colors::border())
                    .child("ASCII"),
            )
        })
}

fn legend_chip(label: Cow<'static, str>, bg: gpui::Hsla, fg: gpui::Hsla) -> impl IntoElement {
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
    ebsp_escapes: &[u32],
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
        let slot = column(col, columns, ascii);
        let Some(&byte) = bytes.get(col) else {
            return slot.into_any_element();
        };
        let index = start + col;
        let absolute = index;
        let local = projection.to_local(index);
        let picked = local.is_some() && local == cursor;
        let (bg, fg) = if local.is_some_and(|i| is_escape(ebsp_escapes, i)) {
            (colors::escape_dim(), colors::escape())
        } else if picked {
            (colors::field(), colors::bg_panel())
        } else if local.is_some_and(|i| highlight.is_some_and(|r| r.contains(&i))) {
            (colors::field().opacity(0.22), colors::text_primary())
        } else if local.is_some() {
            (colors::bg_surface(), colors::text_secondary())
        } else {
            (colors::bg_panel(), colors::text_muted())
        };
        let label = if ascii {
            if byte.is_ascii_graphic() || byte == b' ' {
                (byte as char).to_string()
            } else {
                ".".to_owned()
            }
        } else {
            format!("{byte:02X}")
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
                Tooltip::new(format!("0x{absolute:06X} · {byte:02X} · {byte:08b}"))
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
    let mut label = t!("hex_at", offset = start : {:X}).into_owned();
    for (column, byte) in bytes.iter().enumerate() {
        use std::fmt::Write as _;
        let _ = write!(label, " {byte:02X}");
        if cursor.is_some_and(|i| projection.to_local(start + column) == Some(i)) {
            label.push_str(&t!("hex_selected"));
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
        .text_size(crate::design::metrics().small)
        .child(
            div()
                .w(px(72.) * crate::design::current().text_size.factor())
                .flex_none()
                .text_color(colors::text_muted())
                .child(format!("{start:08X}")),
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
        BitOrder::Msb0 => t!("hex_msb"),
        BitOrder::Lsb0 => t!("hex_lsb"),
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
                        .map_or_else(|| "—".into(), |a| format!("{a:04X}"));
                    let escape = is_escape(&view.tree.ebsp_escapes, offset);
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
                                t!("hex_escape")
                            } else if selected {
                                t!("hex_within")
                            } else {
                                "".into()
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

fn is_escape(escapes: &[u32], offset: usize) -> bool {
    u32::try_from(offset).is_ok_and(|i| escapes.binary_search(&i).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fragment_strip_cannot_consume_the_last_hex_rows() {
        assert!(!room_for_ruler(px(189.), px(35.), px(48.), false));
        assert!(room_for_ruler(px(240.), px(35.), px(48.), false));
        assert!(!room_for_ruler(px(240.), px(35.), px(48.), true));
        assert!(room_for_ruler(px(300.), px(35.), px(48.), true));
    }

    #[test]
    fn fragment_pages_follow_the_actual_wire_offset_and_skip_delimiters() {
        let ranges = (0..10)
            .map(|i| 100 + i * 8..102 + i * 8)
            .collect::<Vec<_>>();
        assert_eq!(fragment_page(&ranges, None), 0);
        assert_eq!(fragment_page(&ranges, Some(125)), 0);
        assert_eq!(fragment_page(&ranges, Some(132)), 1);
        assert_eq!(fragment_page(&ranges, Some(134)), 0);
        assert_eq!(fragment_page(&ranges, Some(173)), 2);
        assert_eq!(fragment_range(6, 2), 4..6);
        assert_eq!(fragment_range(8, usize::MAX), 4..8);
        assert_eq!(fragment_range(10, 2), 8..10);
    }

    #[test]
    fn hex_and_magnifier_share_the_sorted_escape_offsets() {
        let offsets = [1, 5, 12];
        assert!(is_escape(&offsets, 5));
        assert!(!is_escape(&offsets, 4));
        assert!(!is_escape(&[], 0));
        #[cfg(target_pointer_width = "64")]
        assert!(!is_escape(&offsets, (1usize << 32) + 1));
    }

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
