use analyzer_core::StageDataKind;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder,
};

use crate::{
    components::{PanelHeader, StatusBadge},
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::render_summary_section,
    },
    theme::colors,
};

pub struct SignalingStagePresenter;

impl StagePresenter for SignalingStagePresenter {
    fn key(&self) -> &'static str {
        "signaling"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Signaling {
            direction,
            protocol,
            headline,
            sections,
            raw_preview,
        } = ctx.stage
        else {
            return div().into_any_element();
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                PanelHeader::new()
                    .left(StatusBadge::new(direction.badge()).accent())
                    .left(StatusBadge::new(protocol.clone()).config())
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_primary())
                            .child(headline.clone()),
                    ),
            )
            .child(
                div()
                    .id("sig-stage-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(sections.iter().map(render_summary_section))
                    .when_some(raw_preview.clone(), |el, raw| {
                        el.child(
                            div()
                                .p_3()
                                .rounded_md()
                                .bg(colors::bg_panel())
                                .border_1()
                                .border_color(colors::border())
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(colors::text_secondary())
                                        .child("Raw Protocol Payload Preview"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(colors::text_primary())
                                        .child(raw),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}
