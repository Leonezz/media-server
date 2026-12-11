use analyzer_core::StageDataKind;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder,
};

use crate::{
    components::StatusBadge,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::render_summary_section,
    },
    slots::{StageShell, StageSlotContribution},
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
        contributions: Vec<StageSlotContribution>,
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

        let body = div()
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
            });

        StageShell::new(body)
            .header_left(StatusBadge::new(direction.badge()).accent())
            .header_left(StatusBadge::new(protocol.clone()).config())
            .header_right(
                div()
                    .text_xs()
                    .text_color(colors::text_primary())
                    .child(headline.clone()),
            )
            .with_contributions(contributions)
            .into_any_element()
    }
}
