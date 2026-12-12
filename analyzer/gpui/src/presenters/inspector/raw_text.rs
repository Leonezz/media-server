use analyzer_app::AppCommand;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, px,
};

use crate::{
    presenters::registry::{InspectorPresenter, InspectorRenderContext},
    theme::colors,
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

        let mut offset = 0usize;
        let mut lines = Vec::new();
        for (line_idx, raw_line) in text.split('\n').enumerate() {
            let line_len_with_nl = raw_line.len() + 1;
            let start = offset;
            let end = start + raw_line.len();
            offset += line_len_with_nl;
            if ctx
                .reveal_byte
                .is_some_and(|byte| (start..offset).contains(&byte))
            {
                ctx.text_scroll_handle.scroll_to_item(line_idx);
            }
            let trimmed = raw_line.trim_end_matches('\r').to_owned();
            let is_hl = hl_range
                .as_ref()
                .is_some_and(|r| r.start < end && r.end > start);
            lines.push((line_idx, start, trimmed, is_hl));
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
            .children(lines.into_iter().map(|(idx, byte_off, line, is_hl)| {
                let svc = ctx.services.clone();
                div()
                    .id(("txt-line", idx))
                    .flex_none()
                    .w_full()
                    .px_2()
                    .py(px(2.))
                    .rounded_sm()
                    .bg(if is_hl {
                        colors::accent_blue_dim()
                    } else {
                        colors::bg_canvas()
                    })
                    .border_1()
                    .border_color(if is_hl {
                        colors::accent_blue()
                    } else {
                        colors::bg_canvas()
                    })
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_xs()
                    .cursor_pointer()
                    .on_click(move |_ev, window, cx| {
                        svc.dispatch(AppCommand::SelectByteOffset(byte_off), Some(window), cx);
                    })
                    .child(
                        div()
                            .w(px(32.))
                            .text_color(colors::text_muted())
                            .child(format!("{:02}", idx + 1)),
                    )
                    .child(
                        div()
                            .text_color(if is_hl {
                                colors::text_primary()
                            } else {
                                colors::text_secondary()
                            })
                            .child(line),
                    )
            }))
            .into_any_element()
    }
}
