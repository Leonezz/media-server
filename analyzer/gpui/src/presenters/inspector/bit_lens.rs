use analyzer_app::AppCommand;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    components::StatusBadge,
    presenters::{
        inspector::hex_ascii::render_bit_magnifier,
        registry::{InspectorPresenter, InspectorRenderContext},
    },
    theme::colors,
};

pub struct BitLensPresenter;

impl InspectorPresenter for BitLensPresenter {
    fn key(&self) -> &'static str {
        "bit_lens"
    }

    fn render(
        &self,
        ctx: &InspectorRenderContext<'_>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let view = ctx.view;
        let nodes: Vec<_> = view
            .tree
            .nodes
            .iter()
            .filter(|n| n.span.effective_bits > 0)
            .take(64)
            .collect();

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .when_some(ctx.selected_node, |el, node| {
                el.child(render_bit_magnifier(view, ctx.base_addr, node))
            })
            .child(
                div()
                    .id("bit-lens-list")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(nodes.into_iter().enumerate().map(|(i, node)| {
                        let selected = ctx.selected_node.is_some_and(|s| s.id == node.id);
                        let nid = node.id;
                        let svc = ctx.services.clone();
                        div()
                            .id(("bit-lens-row", i))
                            .w_full()
                            .px_2()
                            .py(px(3.))
                            .rounded_sm()
                            .bg(if selected {
                                colors::accent_blue_dim()
                            } else {
                                colors::bg_panel()
                            })
                            .border_1()
                            .border_color(if selected {
                                colors::accent_blue()
                            } else {
                                colors::border()
                            })
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .cursor_pointer()
                            .on_click(move |_ev, window, cx| {
                                svc.dispatch(AppCommand::SelectSyntaxNode(nid), Some(window), cx);
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_color(colors::text_primary())
                                            .child(node.display_name()),
                                    )
                                    .child(div().text_color(colors::text_muted()).child(format!(
                                        "[{}:{} -> {}:{}]",
                                        node.span.start.byte,
                                        node.span.start.bit,
                                        node.span.end.byte,
                                        node.span.end.bit
                                    ))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(node.span.has_emulation_prevention(), |el| {
                                        el.child(StatusBadge::custom(
                                            "0x03",
                                            colors::ebsp_purple_dim(),
                                            colors::ebsp_purple(),
                                        ))
                                    })
                                    .child(div().text_color(colors::config_cyan()).child(format!(
                                        "{}b · {}",
                                        node.span.effective_bits,
                                        node.formatted_value()
                                    ))),
                            )
                    })),
            )
            .into_any_element()
    }
}
