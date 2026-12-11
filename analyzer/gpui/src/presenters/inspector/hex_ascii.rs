use analyzer_app::AppCommand;
use analyzer_core::InspectView;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px,
};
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
        _cx: &mut App,
    ) -> AnyElement {
        let view = ctx.view;
        let highlight_bytes = ctx.highlight_span.map(|s| s.byte_range());
        let total_bytes = view.raw_bytes.len().min(1024);
        let rows: Vec<usize> = (0..total_bytes).step_by(16).collect();

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("hex-grid-scroll")
                    .flex_1()
                    .min_h(px(110.))
                    .w_full()
                    .overflow_y_scroll()
                    .bg(colors::bg_canvas())
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(rows.into_iter().map(|row_start| {
                        let row_end = (row_start + 16).min(total_bytes);
                        let abs_row = ctx.base_addr + row_start;
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .text_xs()
                            .child(
                                div()
                                    .w(px(64.))
                                    .text_color(colors::text_muted())
                                    .child(format!("{abs_row:08x}:")),
                            )
                            .child(div().flex().items_center().gap(px(3.)).children(
                                (row_start..row_end).map(|b_idx| {
                                    let byte = view.raw_bytes[b_idx];
                                    let is_ebsp = ctx.ebsp_set.contains(&(b_idx as u32));
                                    let in_hl = highlight_bytes
                                        .as_ref()
                                        .is_some_and(|r| b_idx >= r.start && b_idx < r.end);
                                    let svc = ctx.services.clone();
                                    div()
                                        .id(("hex-b", b_idx))
                                        .w(px(18.))
                                        .text_center()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .bg(if is_ebsp {
                                            colors::ebsp_purple_dim()
                                        } else if in_hl {
                                            colors::accent_blue_dim()
                                        } else {
                                            colors::bg_canvas()
                                        })
                                        .text_color(if is_ebsp {
                                            colors::ebsp_purple()
                                        } else if in_hl {
                                            colors::text_primary()
                                        } else {
                                            colors::text_secondary()
                                        })
                                        .on_click(move |_ev, window, cx| {
                                            svc.dispatch(
                                                AppCommand::SelectByteOffset(b_idx),
                                                Some(window),
                                                cx,
                                            );
                                        })
                                        .child(format!("{byte:02x}"))
                                }),
                            ))
                            .child(
                                div()
                                    .pl_2()
                                    .border_l_1()
                                    .border_color(colors::border())
                                    .flex()
                                    .items_center()
                                    .children((row_start..row_end).map(|b_idx| {
                                        let byte = view.raw_bytes[b_idx];
                                        let ch = if byte.is_ascii_graphic() || byte == b' ' {
                                            (byte as char).to_string()
                                        } else {
                                            ".".to_owned()
                                        };
                                        let is_ebsp = ctx.ebsp_set.contains(&(b_idx as u32));
                                        let in_hl = highlight_bytes
                                            .as_ref()
                                            .is_some_and(|r| b_idx >= r.start && b_idx < r.end);
                                        let svc = ctx.services.clone();
                                        div()
                                            .id(("asc-b", b_idx))
                                            .w(px(8.))
                                            .text_center()
                                            .cursor_pointer()
                                            .bg(if is_ebsp {
                                                colors::ebsp_purple_dim()
                                            } else if in_hl {
                                                colors::accent_blue_dim()
                                            } else {
                                                colors::bg_canvas()
                                            })
                                            .text_color(if in_hl {
                                                colors::text_primary()
                                            } else {
                                                colors::text_muted()
                                            })
                                            .on_click(move |_ev, window, cx| {
                                                svc.dispatch(
                                                    AppCommand::SelectByteOffset(b_idx),
                                                    Some(window),
                                                    cx,
                                                );
                                            })
                                            .child(ch)
                                    })),
                            )
                    })),
            )
            .when_some(ctx.selected_node, |el, node| {
                el.child(render_bit_magnifier(view, ctx.base_addr, node))
            })
            .into_any_element()
    }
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
