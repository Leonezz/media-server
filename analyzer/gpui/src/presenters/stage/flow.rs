use analyzer_core::StageDataKind;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div,
};

use crate::{
    components::StatusBadge,
    presenters::registry::{StagePresenter, StageRenderContext},
    slots::{StageShell, StageSlotContribution},
    theme::colors,
};

pub struct FlowStagePresenter;

impl StagePresenter for FlowStagePresenter {
    fn key(&self) -> &'static str {
        "flow"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Flow {
            title,
            subtitle,
            steps,
        } = ctx.stage
        else {
            return div().into_any_element();
        };

        let body = div()
            .id("flow-stage-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .children(steps.iter().map(|step| {
                let transition = match &step.from_state {
                    Some(from) => format!("{from}  →  {}", step.to_state),
                    None => step.to_state.clone(),
                };
                div()
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(colors::bg_panel())
                    .border_1()
                    .border_color(colors::border())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_color(colors::text_muted())
                                    .child(format!("#{}", step.index)),
                            )
                            .child(StatusBadge::new(step.protocol.clone()).config())
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(colors::text_primary())
                                    .child(transition),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_color(colors::text_secondary())
                                    .child(step.detail.clone()),
                            )
                            .child(
                                div()
                                    .text_color(colors::text_muted())
                                    .child(format!("{} ms", step.timestamp_us / 1000)),
                            ),
                    )
            }));

        StageShell::new(body)
            .header_left(StatusBadge::new("STATE FLOW").config())
            .header_left(
                div()
                    .text_xs()
                    .text_color(colors::text_primary())
                    .child(title.clone()),
            )
            .header_right(
                div()
                    .text_xs()
                    .text_color(colors::text_secondary())
                    .child(subtitle.clone()),
            )
            .with_contributions(contributions)
            .into_any_element()
    }
}
