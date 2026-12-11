use analyzer_app::AppCommand;
use analyzer_core::{EntityAnchor, StageDataKind};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder,
};
use gpui_kit::component::{Sizable as _, button::Button};

use crate::{
    components::{PanelHeader, StatusBadge},
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::render_summary_section,
    },
    theme::colors,
};

pub struct ConfigStagePresenter;

impl StagePresenter for ConfigStagePresenter {
    fn key(&self) -> &'static str {
        "config"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Config {
            title,
            subtitle,
            sections,
            sub_units,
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
                    .left(StatusBadge::new("CONFIG RECORD").config())
                    .left(
                        div()
                            .text_xs()
                            .text_color(colors::text_primary())
                            .child(title.clone()),
                    )
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(subtitle.clone()),
                    ),
            )
            .child(
                div()
                    .id("config-stage-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(sections.iter().map(render_summary_section))
                    .when(!sub_units.is_empty(), |el| {
                        el.child(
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
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(colors::config_cyan())
                                        .child("Embedded Config Sub-Units (click to inspect in Zone 4)"),
                                )
                                .child(
                                    div().flex().flex_wrap().gap_2().children(
                                        sub_units.iter().enumerate().map(|(i, (su_id, label))| {
                                            let su_id = *su_id;
                                            let svc = ctx.services.clone();
                                            Button::new(("cfg-sub", i))
                                                .label(label.clone())
                                                .xsmall()
                                                .outline()
                                                .on_click(move |_ev, window, cx| {
                                                    svc.dispatch(
                                                        AppCommand::SelectAnchor(
                                                            EntityAnchor::SubUnit(su_id),
                                                        ),
                                                        Some(window),
                                                        cx,
                                                    );
                                                })
                                        }),
                                    ),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}
