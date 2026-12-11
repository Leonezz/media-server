use analyzer_app::{AppCommand, TimelineAxisMode, TimelineCurveOverlay, TimelineDimension};
use analyzer_core::TimelineItemCategory;
use gpui::{
    Anchor, Context, IntoElement, ParentElement, Render, Styled, Subscription, Window,
    assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    checkbox::Checkbox,
    popover::Popover,
    separator::Separator,
    switch::Switch,
};

use crate::{
    actions::{ClearMarks, MarkIn, MarkOut},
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

impl Render for TimelinePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            dimension,
            type_filter,
            curve,
            axis_mode,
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
                tab.timeline_dimension,
                tab.timeline_type_filter,
                tab.timeline_curve,
                tab.timeline_axis,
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

        let enabled_cats = usize::from(type_filter.video)
            + usize::from(type_filter.audio)
            + usize::from(type_filter.config)
            + usize::from(type_filter.signaling);
        let curve_short = match curve {
            TimelineCurveOverlay::None => "",
            TimelineCurveOverlay::BitrateKbps => "Bitrate",
            TimelineCurveOverlay::DeltaPtsMs => "ΔPTS",
            TimelineCurveOverlay::CtsMs => "CTS",
        };
        let view_customized = enabled_cats < 4
            || curve != TimelineCurveOverlay::None
            || axis_mode == TimelineAxisMode::TimeProportional;
        let view_label = if enabled_cats < 4 {
            format!("View ({enabled_cats}/4)")
        } else if curve != TimelineCurveOverlay::None {
            format!("View · {curve_short}")
        } else {
            "View".to_owned()
        };

        let svc_dim_f = self.services.clone();
        let svc_dim_p = self.services.clone();
        let svc_view_pop = self.services.clone();
        let vp_reset = self.services.viewport.clone();
        let svc_in = self.services.clone();
        let svc_out = self.services.clone();
        let svc_clr = self.services.clone();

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
                                    .child("Timeline"),
                            )
                            .child(
                                ButtonGroup::new("tl-dim-group")
                                    .xsmall()
                                    .outline()
                                    .child(
                                        Button::new("tl-dim-frames")
                                            .label("Frames")
                                            .selected(dimension == TimelineDimension::Frames)
                                            .on_click(move |_ev, window, cx| {
                                                svc_dim_f.dispatch(
                                                    AppCommand::SetTimelineDimension(
                                                        TimelineDimension::Frames,
                                                    ),
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    )
                                    .child(
                                        Button::new("tl-dim-pkts")
                                            .label("Packets")
                                            .selected(dimension == TimelineDimension::Packets)
                                            .on_click(move |_ev, window, cx| {
                                                svc_dim_p.dispatch(
                                                    AppCommand::SetTimelineDimension(
                                                        TimelineDimension::Packets,
                                                    ),
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    ),
                            )
                            .child(
                                Popover::new("tl-view-popover")
                                    .anchor(Anchor::TopLeft)
                                    .trigger({
                                        let btn = Button::new("tl-view-trigger")
                                            .icon(IconName::SlidersHorizontal)
                                            .label(view_label)
                                            .dropdown_caret(true)
                                            .xsmall()
                                            .tooltip("Track filters, overlay curve, and time axis");
                                        if view_customized {
                                            btn.primary()
                                        } else {
                                            btn.outline()
                                        }
                                    })
                                    .content(move |_state, _window, cx| {
                                        let (cur_filter, cur_curve, cur_axis) = {
                                            let tab = svc_view_pop.engine.read(cx).active_tab();
                                            (
                                                tab.timeline_type_filter,
                                                tab.timeline_curve,
                                                tab.timeline_axis,
                                            )
                                        };
                                        let cats = [
                                            ("tl-chk-video", "Video", TimelineItemCategory::Video, cur_filter.video),
                                            ("tl-chk-audio", "Audio", TimelineItemCategory::Audio, cur_filter.audio),
                                            ("tl-chk-config", "Config", TimelineItemCategory::Config, cur_filter.config),
                                            ("tl-chk-sig", "Signaling", TimelineItemCategory::Signaling, cur_filter.signaling),
                                        ];
                                        let curves = [
                                            ("tl-c-off", "Off", TimelineCurveOverlay::None),
                                            ("tl-c-br", "Bitrate", TimelineCurveOverlay::BitrateKbps),
                                            ("tl-c-dpts", "ΔPTS", TimelineCurveOverlay::DeltaPtsMs),
                                            ("tl-c-cts", "CTS", TimelineCurveOverlay::CtsMs),
                                        ];
                                        let svc_axis = svc_view_pop.clone();

                                        div()
                                            .w(px(236.))
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .text_xs()
                                            .child(
                                                div()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(colors::text_muted())
                                                    .child("Track Visibility"),
                                            )
                                            .child(
                                                div().flex().flex_col().gap_1().children(
                                                    cats.into_iter().map(
                                                        |(id, lbl, cat, checked)| {
                                                            let svc = svc_view_pop.clone();
                                                            Checkbox::new(id)
                                                                .xsmall()
                                                                .label(lbl)
                                                                .checked(checked)
                                                                .on_click(move |_checked, w, cx| {
                                                                    svc.dispatch(
                                                                        AppCommand::ToggleTimelineCategory(cat),
                                                                        Some(w),
                                                                        cx,
                                                                    );
                                                                })
                                                        },
                                                    ),
                                                ),
                                            )
                                            .child(Separator::horizontal())
                                            .child(
                                                div()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(colors::text_muted())
                                                    .child("Overlay Curve"),
                                            )
                                            .child(
                                                ButtonGroup::new("tl-curve-group")
                                                    .xsmall()
                                                    .outline()
                                                    .children(curves.into_iter().map(
                                                        |(id, lbl, variant)| {
                                                            let svc = svc_view_pop.clone();
                                                            Button::new(id)
                                                                .label(lbl)
                                                                .selected(cur_curve == variant)
                                                                .on_click(move |_, w, cx| {
                                                                    svc.dispatch(
                                                                        AppCommand::SetTimelineCurve(variant),
                                                                        Some(w),
                                                                        cx,
                                                                    );
                                                                })
                                                        },
                                                    )),
                                            )
                                            .child(Separator::horizontal())
                                            .child(
                                                Switch::new("tl-axis-switch")
                                                    .xsmall()
                                                    .label("Time-Scaled Axis")
                                                    .checked(
                                                        cur_axis == TimelineAxisMode::TimeProportional,
                                                    )
                                                    .on_change(move |checked, w, cx| {
                                                        let next = if *checked {
                                                            TimelineAxisMode::TimeProportional
                                                        } else {
                                                            TimelineAxisMode::IndexUniform
                                                        };
                                                        svc_axis.dispatch(
                                                            AppCommand::SetTimelineAxis(next),
                                                            Some(w),
                                                            cx,
                                                        );
                                                    }),
                                            )
                                    }),
                            )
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
                                        .tooltip("Reset timeline zoom")
                                        .on_click(move |_ev, _w, cx| {
                                            vp_reset.update(cx, |state, cx| {
                                                state.reset_timeline_view();
                                                cx.notify();
                                            });
                                        }),
                                )
                            })
                            .child(
                                ButtonGroup::new("tl-marks-group")
                                    .xsmall()
                                    .outline()
                                    .child(
                                        Button::new("tl-mark-in")
                                            .label("In")
                                            .tooltip_with_action(
                                                "Mark range In",
                                                &MarkIn,
                                                Some("AnalyzerWorkbench"),
                                            )
                                            .on_click(move |_ev, window, cx| {
                                                svc_in.dispatch(
                                                    AppCommand::MarkIn,
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    )
                                    .child(
                                        Button::new("tl-mark-out")
                                            .label("Out")
                                            .tooltip_with_action(
                                                "Mark range Out",
                                                &MarkOut,
                                                Some("AnalyzerWorkbench"),
                                            )
                                            .on_click(move |_ev, window, cx| {
                                                svc_out.dispatch(
                                                    AppCommand::MarkOut,
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    ),
                            )
                            .when(has_marks, |el| {
                                el.child(
                                    Button::new("tl-mark-clr")
                                        .icon(IconName::X)
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .tooltip_with_action(
                                            "Clear In/Out marks",
                                            &ClearMarks,
                                            Some("AnalyzerWorkbench"),
                                        )
                                        .on_click(move |_ev, window, cx| {
                                            svc_clr.dispatch(
                                                AppCommand::ClearMarks,
                                                Some(window),
                                                cx,
                                            );
                                        }),
                                )
                            }),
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
