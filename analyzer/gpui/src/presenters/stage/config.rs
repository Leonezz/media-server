use analyzer_app::AppCommand;
use analyzer_app::StageDataKind;
use analyzer_core::{EntityAnchor, TrackKind};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    components::slots::{StageShell, StageSlotContribution},
    components::{StatusBadge, action},
    design::colors,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::{render_entity_diagnostics, render_summary_section, render_syntax_highlights},
    },
};

pub struct ConfigStagePresenter;

impl StagePresenter for ConfigStagePresenter {
    fn key(&self) -> &'static str {
        "config"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        _window: &mut Window,
        cx: &mut App,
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

        let tracks_overview = {
            let store = ctx.services.engine.read(cx);
            let tab = store.active_tab();
            if tab.selection.anchor == EntityAnchor::ContainerHeader
                && !tab.session.tracks.is_empty()
            {
                tab.session
                    .tracks
                    .iter()
                    .map(|t| {
                        let kind_lbl = match t.kind {
                            TrackKind::Video => "视频",
                            TrackKind::Audio => "音频",
                            TrackKind::Script => "脚本",
                            TrackKind::Signaling => "信令",
                        };
                        let params = match (t.width, t.height, t.sample_rate, t.channels) {
                            (Some(w), Some(h), _, _) => format!("{w}×{h}"),
                            (_, _, Some(sr), Some(ch)) => format!("{sr} Hz · {ch} 声道"),
                            (_, _, Some(sr), None) => format!("{sr} Hz"),
                            _ => t.label.clone(),
                        };
                        (t.id, kind_lbl, t.codec.short_name().to_owned(), params)
                    })
                    .collect()
            } else {
                Vec::new()
            }
        };

        let mut body = div()
            .id("config-stage-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_3();

        if let Some(diag) = render_entity_diagnostics(ctx.services, cx) {
            body = body.child(diag);
        }

        body = body
            .children(sections.iter().map(render_summary_section))
            .when(!tracks_overview.is_empty(), |el| {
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
                                .text_color(colors::text_secondary())
                                .child("容器中的轨道"),
                        )
                        .children(tracks_overview.into_iter().enumerate().map(
                            |(i, (tid, kind_lbl, codec, params))| {
                                let svc = ctx.services.clone();
                                div()
                                    .w_full()
                                    .py(px(3.))
                                    .border_b_1()
                                    .border_color(colors::bg_elevated())
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .justify_between()
                                    .text_xs()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(StatusBadge::new(kind_lbl).config())
                                            .child(
                                                div()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(colors::text_primary())
                                                    .child(format!("轨道 #{} · {codec}", tid.0)),
                                            )
                                            .child(
                                                div()
                                                    .text_color(colors::text_secondary())
                                                    .child(params),
                                            ),
                                    )
                                    .child(
                                        action(("hdr-track-cfg", i))
                                            .label("查看配置")
                                            .outline()
                                            .on_click(move |_ev, window, cx| {
                                                svc.dispatch(
                                                    AppCommand::SelectAnchor(
                                                        EntityAnchor::TrackConfig(tid),
                                                    ),
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    )
                            },
                        )),
                )
            })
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
                                .text_color(colors::config())
                                .child("配置单元"),
                        )
                        .child(div().flex().flex_wrap().gap_2().children(
                            sub_units.iter().enumerate().map(|(i, (su_id, label))| {
                                let su_id = *su_id;
                                let svc = ctx.services.clone();
                                action(("cfg-sub", i))
                                    .label(label.clone())
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc.dispatch(
                                            AppCommand::SelectAnchor(EntityAnchor::SubUnit(su_id)),
                                            Some(window),
                                            cx,
                                        );
                                    })
                            }),
                        )),
                )
            });

        if let Some(highlights) = render_syntax_highlights(ctx.services, cx) {
            body = body.child(highlights);
        }

        StageShell::new(body)
            .header_left(StatusBadge::new("配置记录").config())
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
