use analyzer_app::AppCommand;
use analyzer_core::ByteBacking;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    design::colors,
    presenters::registry::{InspectorPresenter, InspectorRenderContext},
};

pub struct RawTextPresenter;

impl InspectorPresenter for RawTextPresenter {
    fn key(&self) -> &'static str {
        "raw_text"
    }

    fn render(
        &self,
        ctx: &InspectorRenderContext<'_>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let text = std::str::from_utf8(&ctx.view.raw_bytes).unwrap_or("<non-utf8>");
        let hl_range = ctx.selected_node.map(|node| node.span.byte_range());

        let is_transport = matches!(ctx.view.backing, ByteBacking::Transport { .. });
        let mut offset = 0usize;
        let mut lines = Vec::new();
        for (line_idx, raw_line) in text.split_inclusive('\n').enumerate() {
            let start = offset;
            offset += raw_line.len();
            let (line, delimiter) = if let Some(line) = raw_line.strip_suffix("\r\n") {
                (line, "CRLF")
            } else if let Some(line) = raw_line.strip_suffix('\n') {
                (line, "LF")
            } else {
                (raw_line, "")
            };
            if ctx
                .reveal_byte
                .is_some_and(|byte| (start..offset).contains(&byte))
            {
                ctx.text_scroll_handle.scroll_to_item(line_idx);
            }
            let is_hl = hl_range
                .as_ref()
                .is_some_and(|r| r.start < offset && r.end > start);
            lines.push((line_idx, start, line.to_owned(), delimiter, is_hl));
        }

        div()
            .id("raw-text-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(ctx.text_scroll_handle)
            .p_2()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(
                lines
                    .into_iter()
                    .map(|(idx, byte_off, line, delimiter, is_hl)| {
                        let svc = ctx.services.clone();
                        let delimiter_offset = byte_off + line.len();
                        div()
                            .id(("txt-line", idx))
                            .flex_none()
                            .w_full()
                            .px_2()
                            .py(px(2.))
                            .rounded_sm()
                            .bg(if is_hl {
                                colors::field_dim()
                            } else {
                                colors::bg_canvas()
                            })
                            .border_1()
                            .border_color(if is_hl {
                                colors::field()
                            } else {
                                colors::bg_canvas()
                            })
                            .flex()
                            .items_center()
                            .gap_3()
                            .text_xs()
                            .cursor_pointer()
                            .on_click(move |_ev, window, cx| {
                                svc.dispatch(
                                    AppCommand::SelectByteOffset(byte_off),
                                    Some(window),
                                    cx,
                                );
                            })
                            .child(
                                div()
                                    .w(px(32.))
                                    .text_color(colors::text_muted())
                                    .child(format!("{:02}", idx + 1)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_color(if is_hl {
                                        colors::text_primary()
                                    } else {
                                        colors::text_secondary()
                                    })
                                    .child(line),
                            )
                            .when(is_transport && !delimiter.is_empty(), |el| {
                                let svc = ctx.services.clone();
                                el.child(
                                    div()
                                        .id(("transport-eol", idx))
                                        .flex_none()
                                        .text_color(colors::config())
                                        .text_size(px(10.))
                                        .child(delimiter)
                                        .on_click(move |_, window, cx| {
                                            cx.stop_propagation();
                                            svc.dispatch(
                                                AppCommand::SelectByteOffset(delimiter_offset),
                                                Some(window),
                                                cx,
                                            );
                                        }),
                                )
                            })
                    }),
            )
            .into_any_element()
    }
}
