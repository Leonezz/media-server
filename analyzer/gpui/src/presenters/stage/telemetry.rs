use analyzer_core::StageDataKind;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, px,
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

pub struct TelemetryStagePresenter;

impl StagePresenter for TelemetryStagePresenter {
    fn key(&self) -> &'static str {
        "telemetry"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Telemetry {
            title,
            subtitle,
            sections,
            series,
        } = ctx.stage
        else {
            return div().into_any_element();
        };

        let body = div()
            .id("telemetry-stage-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .children(series.iter().map(|s| {
                let max_val = s
                    .points
                    .iter()
                    .map(|p| p.value.abs())
                    .fold(1.0f32, f32::max);
                div()
                    .p_3()
                    .rounded_md()
                    .bg(colors::bg_panel())
                    .border_1()
                    .border_color(colors::border())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(colors::text_primary())
                                    .child(s.name.clone()),
                            )
                            .child(div().text_color(colors::text_muted()).child(format!(
                                "{} points ({})",
                                s.points.len(),
                                s.unit
                            ))),
                    )
                    .child(
                        div()
                            .h(px(90.))
                            .w_full()
                            .bg(colors::bg_canvas())
                            .border_1()
                            .border_color(colors::border())
                            .rounded_sm()
                            .px_2()
                            .py_1()
                            .flex()
                            .items_end()
                            .gap(px(2.))
                            .children(s.points.iter().map(|pt| {
                                let frac = (pt.value.abs() / max_val).clamp(0.06, 1.0);
                                div()
                                    .flex_1()
                                    .h(px(frac * 72.0))
                                    .rounded_t(px(2.))
                                    .bg(colors::accent_blue())
                            })),
                    )
            }))
            .children(sections.iter().map(|sec| render_summary_section(sec, cx)));

        StageShell::new(body)
            .header_left(StatusBadge::new("TELEMETRY").accent())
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
