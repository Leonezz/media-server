use analyzer_app::{AppCommand, TimelineAxisMode, TimelineDimension};
use analyzer_core::TimelineItemCategory;
use gpui::{
    Context, IntoElement, ParentElement, Render, Styled, Subscription, Window, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{
    components::StatusBadge,
    presenters::{PresenterRegistry, TimelineLaneContext, timeline::filtered_timeline_items},
    slots::LaneSlot,
    stores::AppServices,
    theme::colors,
};

pub struct TimelinePanel {
    services: AppServices,
    _subscriptions: Vec<Subscription>,
}

impl TimelinePanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub_engine = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let sub_vp = cx.observe(&services.viewport, |_, _, cx| cx.notify());
        Self {
            services,
            _subscriptions: vec![sub_engine, sub_vp],
        }
    }
}

fn cat_toggle_btn(
    services: &AppServices,
    id: &'static str,
    label: &'static str,
    cat: TimelineItemCategory,
    active: bool,
) -> Button {
    let svc = services.clone();
    let btn = Button::new(id)
        .label(label)
        .xsmall()
        .on_click(move |_ev, window, cx| {
            svc.dispatch(AppCommand::ToggleTimelineCategory(cat), Some(window), cx);
        });
    if active { btn.primary() } else { btn.outline() }
}

impl Render for TimelinePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            next_axis,
            axis_label,
            dimension,
            type_filter,
            curve,
            mark_range,
            has_marks,
            summary_txt,
            hover_readout,
            zoom,
        ) = {
            let store = self.services.engine.read(cx);
            let vp = self.services.viewport.read(cx);
            let tab = store.active_tab();
            let tl = &tab.timeline_model;
            let (filtered_items, _, _) = filtered_timeline_items(tab);
            let next_axis = match tab.timeline_axis {
                TimelineAxisMode::TimeProportional => TimelineAxisMode::IndexUniform,
                TimelineAxisMode::IndexUniform => TimelineAxisMode::TimeProportional,
            };
            let axis_label = match tab.timeline_axis {
                TimelineAxisMode::TimeProportional => "Time-Scaled",
                TimelineAxisMode::IndexUniform => "Frame-Uniform",
            };
            let mark_range = tab.normalized_mark_range();
            let has_marks = tab.mark_in.is_some() || tab.mark_out.is_some();
            let summary_txt = match tab.timeline_dimension {
                TimelineDimension::Frames => format!(
                    "{}/{} frames · {} ms · {} B",
                    filtered_items.len(),
                    tl.frame_items.len(),
                    tab.session.summary.duration_ms,
                    tab.session.summary.total_bytes
                ),
                TimelineDimension::Packets => format!(
                    "{}/{} pkts · {} ms · {} B",
                    filtered_items.len(),
                    tl.packet_items.len(),
                    tab.session.summary.duration_ms,
                    tab.session.summary.total_bytes
                ),
            };
            let hover_readout = vp
                .timeline_hover_idx
                .and_then(|idx| filtered_items.get(idx))
                .map(|item| {
                    format!(
                        "{} · {:.1}ms · {} B",
                        item.label,
                        item.timestamp_us as f64 / 1000.0,
                        item.byte_len
                    )
                });
            (
                next_axis,
                axis_label,
                tab.timeline_dimension,
                tab.timeline_type_filter,
                tab.timeline_curve,
                mark_range,
                has_marks,
                summary_txt,
                hover_readout,
                vp.timeline_zoom,
            )
        };

        let rendered_lanes: Vec<_> = {
            let store = self.services.engine.read(cx);
            let vp = self.services.viewport.read(cx);
            let tab = store.active_tab();
            let reg = cx.global::<PresenterRegistry>();
            let ctx = TimelineLaneContext {
                services: &self.services,
                tab,
                viewport: vp,
                style: &reg.style,
                mark_range,
            };
            reg.timeline_lanes()
                .into_iter()
                .filter(|lane| lane.is_visible(&ctx))
                .map(|lane| {
                    LaneSlot::new(lane.height(), lane.render(&ctx, window))
                        .top_divider(lane.top_divider())
                })
                .collect()
        };

        let svc_dim_f = self.services.clone();
        let svc_dim_p = self.services.clone();
        let svc_curve = self.services.clone();
        let vp_reset = self.services.viewport.clone();
        let svc_in = self.services.clone();
        let svc_out = self.services.clone();
        let svc_clr = self.services.clone();
        let svc_slice = self.services.clone();
        let svc_doc = self.services.clone();
        let svc_axis = self.services.clone();

        div()
            .w_full()
            .h(px(116.))
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .flex_col()
            .px_3()
            .py_1()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_color(colors::text_secondary())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("ZONE 1 · TIMELINE"),
                            )
                            .child({
                                let btn = Button::new("tl-dim-frames")
                                    .label("Frames")
                                    .xsmall()
                                    .on_click(move |_ev, window, cx| {
                                        svc_dim_f.dispatch(
                                            AppCommand::SetTimelineDimension(
                                                TimelineDimension::Frames,
                                            ),
                                            Some(window),
                                            cx,
                                        );
                                    });
                                if dimension == TimelineDimension::Frames {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            })
                            .child({
                                let btn = Button::new("tl-dim-pkts")
                                    .label("Packets")
                                    .xsmall()
                                    .on_click(move |_ev, window, cx| {
                                        svc_dim_p.dispatch(
                                            AppCommand::SetTimelineDimension(
                                                TimelineDimension::Packets,
                                            ),
                                            Some(window),
                                            cx,
                                        );
                                    });
                                if dimension == TimelineDimension::Packets {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            })
                            .child(cat_toggle_btn(
                                &self.services,
                                "tl-cat-video",
                                "■ Video",
                                TimelineItemCategory::Video,
                                type_filter.video,
                            ))
                            .child(cat_toggle_btn(
                                &self.services,
                                "tl-cat-audio",
                                "● Audio",
                                TimelineItemCategory::Audio,
                                type_filter.audio,
                            ))
                            .child(cat_toggle_btn(
                                &self.services,
                                "tl-cat-config",
                                "◆ Config",
                                TimelineItemCategory::Config,
                                type_filter.config,
                            ))
                            .child(cat_toggle_btn(
                                &self.services,
                                "tl-cat-sig",
                                "▲ Signal",
                                TimelineItemCategory::Signaling,
                                type_filter.signaling,
                            ))
                            .child(div().text_color(colors::text_muted()).child(summary_txt))
                            .when_some(hover_readout, |el, txt| {
                                el.child(StatusBadge::new(txt).config())
                            })
                            .when_some(mark_range, |el, (s, e)| {
                                el.child(StatusBadge::new(format!("[I:#{s}..O:#{e}]")).accent())
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(zoom > 1.01, |el| {
                                el.child(
                                    Button::new("tl-zoom-reset")
                                        .label(format!("{zoom:.1}×"))
                                        .xsmall()
                                        .ghost()
                                        .on_click(move |_ev, _w, cx| {
                                            vp_reset.update(cx, |state, cx| {
                                                state.reset_timeline_view();
                                                cx.notify();
                                            });
                                        }),
                                )
                            })
                            .child(
                                Button::new("tl-curve-toggle")
                                    .label(curve.label())
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_curve.dispatch(
                                            AppCommand::SetTimelineCurve(curve.next()),
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                Button::new("tl-mark-in")
                                    .label("In (I)")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_in.dispatch(AppCommand::MarkIn, Some(window), cx);
                                    }),
                            )
                            .child(
                                Button::new("tl-mark-out")
                                    .label("Out (O)")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_out.dispatch(AppCommand::MarkOut, Some(window), cx);
                                    }),
                            )
                            .when(has_marks, |el| {
                                el.child(
                                    Button::new("tl-mark-clr")
                                        .label("Clear")
                                        .xsmall()
                                        .ghost()
                                        .on_click(move |_ev, window, cx| {
                                            svc_clr.dispatch(
                                                AppCommand::ClearMarks,
                                                Some(window),
                                                cx,
                                            );
                                        }),
                                )
                            })
                            .child(
                                Button::new("tl-export-slice")
                                    .label("Export Slice")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_slice.dispatch(
                                            AppCommand::RequestExportSlice,
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                Button::new("tl-export-doc")
                                    .label("Doctor Report")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_doc.dispatch(
                                            AppCommand::RequestExportReport,
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                Button::new("timeline-axis-toggle")
                                    .label(format!("Axis: {axis_label}"))
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_axis.dispatch(
                                            AppCommand::SetTimelineAxis(next_axis),
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .bg(colors::bg_surface())
                    .border_1()
                    .border_color(colors::border())
                    .rounded_sm()
                    .px_2()
                    .py_1()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .gap(px(2.))
                    .children(rendered_lanes),
            )
    }
}
