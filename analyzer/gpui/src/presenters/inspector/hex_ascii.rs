use std::{collections::HashSet, sync::Arc};

use analyzer_app::AppCommand;
use analyzer_core::{ByteSource, InspectView};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::ActiveTheme as _;
use wire_codec::{BitPos, SyntaxNode};

use crate::{
    components::StatusBadge,
    presenters::registry::{InspectorPresenter, InspectorRenderContext},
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
        let highlight_bytes = ctx.highlight_span.map(|s| s.byte_range());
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
                    .child(format!(
                        "{total_bytes} B · {} B selected · {row_count} rows",
                        layer_range.len(),
                    )),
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
                        "Selected",
                        colors::bg_surface(),
                        colors::text_secondary(),
                    ))
                    .child(legend_chip(
                        "Field",
                        colors::accent_blue_dim(),
                        colors::text_primary(),
                    ))
                    .child(legend_chip(
                        "0x03 EBSP",
                        colors::ebsp_purple_dim(),
                        colors::ebsp_purple(),
                    )),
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
                    .overflow_hidden()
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
                                            &ebsp_set,
                                            &services,
                                        )
                                        .into_any_element()
                                    })
                                    .collect()
                            }
                        })
                        .track_scroll(ctx.hex_scroll_handle)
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
                |el, node| el.child(render_bit_magnifier(view, ctx.base_addr, node)),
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
    layer_range: &std::ops::Range<usize>,
    highlight_bytes: Option<&std::ops::Range<usize>>,
    ebsp_set: &HashSet<u32>,
    services: &crate::stores::AppServices,
) -> impl IntoElement {
    let row_start = row_idx * 16;
    let row_end = (row_start + 16).min(display_source.len());
    let display_bytes = display_source
        .slice_bytes(row_start..row_end)
        .unwrap_or_default();
    let row_len = row_end.saturating_sub(row_start);
    let abs_row = display_base + row_start;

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
                .flex_shrink_0()
                .text_color(colors::text_muted())
                .child(format!("{abs_row:08x}:")),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .children((0..16usize).map(|col| {
                    if col >= row_len {
                        return div()
                            .w(px(20.))
                            .when(col == 7, |el| el.mr_2())
                            .into_any_element();
                    }
                    let b_idx = row_start + col;
                    let byte = display_bytes[col];
                    let layer_off = layer_local_offset(b_idx, layer_range);
                    let in_layer = layer_off.is_some();
                    let is_ebsp = layer_off.is_some_and(|lo| ebsp_set.contains(&(lo as u32)));
                    let in_field = layer_off.is_some_and(|lo| {
                        highlight_bytes.is_some_and(|r| lo >= r.start && lo < r.end)
                    });

                    let (bg, fg) = if is_ebsp {
                        (colors::ebsp_purple_dim(), colors::ebsp_purple())
                    } else if in_field {
                        (colors::accent_blue_dim(), colors::text_primary())
                    } else if in_layer {
                        (colors::bg_surface(), colors::text_secondary())
                    } else {
                        (colors::bg_canvas(), colors::text_muted())
                    };

                    let abs_off = display_base + b_idx;
                    let svc = services.clone();
                    div()
                        .id(("hex-b", b_idx))
                        .w(px(20.))
                        .when(col == 7, |el| el.mr_2())
                        .text_center()
                        .rounded_sm()
                        .bg(bg)
                        .text_color(fg)
                        .cursor_pointer()
                        .on_click(move |_ev, window, cx| {
                            let cmd = match layer_off {
                                Some(lo) => AppCommand::SelectByteOffset(lo),
                                None => AppCommand::SelectStreamByteOffset(abs_off),
                            };
                            svc.dispatch(cmd, Some(window), cx);
                        })
                        .child(format!("{byte:02x}"))
                        .into_any_element()
                })),
        )
        .child(
            div()
                .pl_2()
                .border_l_1()
                .border_color(colors::border())
                .flex()
                .items_center()
                .children((0..16usize).map(|col| {
                    if col >= row_len {
                        return div().w(px(8.)).into_any_element();
                    }
                    let b_idx = row_start + col;
                    let byte = display_bytes[col];
                    let ch = if byte.is_ascii_graphic() || byte == b' ' {
                        (byte as char).to_string()
                    } else {
                        ".".to_owned()
                    };
                    let layer_off = layer_local_offset(b_idx, layer_range);
                    let in_layer = layer_off.is_some();
                    let is_ebsp = layer_off.is_some_and(|lo| ebsp_set.contains(&(lo as u32)));
                    let in_field = layer_off.is_some_and(|lo| {
                        highlight_bytes.is_some_and(|r| lo >= r.start && lo < r.end)
                    });

                    let (bg, fg) = if is_ebsp {
                        (colors::ebsp_purple_dim(), colors::ebsp_purple())
                    } else if in_field {
                        (colors::accent_blue_dim(), colors::text_primary())
                    } else if in_layer {
                        (colors::bg_surface(), colors::text_secondary())
                    } else {
                        (colors::bg_canvas(), colors::text_muted())
                    };

                    let abs_off = display_base + b_idx;
                    let svc = services.clone();
                    div()
                        .id(("asc-b", b_idx))
                        .w(px(8.))
                        .text_center()
                        .bg(bg)
                        .text_color(fg)
                        .cursor_pointer()
                        .on_click(move |_ev, window, cx| {
                            let cmd = match layer_off {
                                Some(lo) => AppCommand::SelectByteOffset(lo),
                                None => AppCommand::SelectStreamByteOffset(abs_off),
                            };
                            svc.dispatch(cmd, Some(window), cx);
                        })
                        .child(ch)
                        .into_any_element()
                })),
        )
}

pub fn render_bit_magnifier(
    view: &InspectView,
    base_addr: usize,
    node: &SyntaxNode,
) -> impl IntoElement {
    let byte_range = node.span.byte_range();
    let max_bytes = 4usize;
    let slice_end = (byte_range.start + max_bytes)
        .min(byte_range.end)
        .min(view.raw_bytes.len());
    let slice_start = byte_range.start.min(slice_end);
    let bytes = &view.raw_bytes[slice_start..slice_end];

    div()
        .w_full()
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
                .child(div().text_color(colors::text_secondary()).child(format!(
                    "Bit Magnifier · {} [{}:{} -> {}:{}] · {} eff bits",
                    node.display_name(),
                    node.span.start.byte,
                    node.span.start.bit,
                    node.span.end.byte,
                    node.span.end.bit,
                    node.span.effective_bits
                )))
                .when(node.span.has_emulation_prevention(), |el| {
                    el.child(StatusBadge::custom(
                        "Crosses 0x03 EBSP",
                        colors::ebsp_purple_dim(),
                        colors::ebsp_purple(),
                    ))
                }),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(bytes.iter().enumerate().map(|(rel_idx, &byte_val)| {
                    let abs_byte = (slice_start + rel_idx) as u32;
                    let stream_byte = base_addr + slice_start + rel_idx;
                    let is_escape = view.tree.ebsp_escapes.binary_search(&abs_byte).is_ok();
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .px_1()
                        .py(px(2.))
                        .rounded_sm()
                        .bg(colors::bg_panel())
                        .border_1()
                        .border_color(if is_escape {
                            colors::ebsp_purple()
                        } else {
                            colors::border()
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_muted())
                                .mr_1()
                                .child(format!("{stream_byte:04x}:")),
                        )
                        .children((0..8u8).map(|bit_idx| {
                            let bit_val = (byte_val >> (7 - bit_idx)) & 1;
                            let pos = BitPos::new(abs_byte, bit_idx);
                            let in_span = !is_escape && node.span.contains_bit(pos);
                            div()
                                .w(px(14.))
                                .h(px(16.))
                                .rounded_sm()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .bg(if is_escape {
                                    colors::ebsp_purple_dim()
                                } else if in_span {
                                    colors::accent_blue()
                                } else {
                                    colors::bg_elevated()
                                })
                                .text_color(if in_span || is_escape {
                                    colors::text_primary()
                                } else {
                                    colors::text_muted()
                                })
                                .child(if bit_val == 1 { "1" } else { "0" })
                        }))
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::layer_local_offset;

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
