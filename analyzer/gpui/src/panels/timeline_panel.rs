use analyzer_app::TimelineItemCategory;
use analyzer_app::{AppCommand, ScrollTarget, TimelineCurveOverlay, TimelineDimension};
use gpui::{
    Anchor, Context, IntoElement, ParentElement, Render, Styled, Subscription, Window,
    assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    checkbox::Checkbox,
    popover::Popover,
    separator::Separator,
};

use crate::{
    actions::ClearMarks,
    components::StatusBadge,
    presenters::{PresenterRegistry, TimelineLaneContext, timeline::TimelineLayout},
    slots::LaneSlot,
    stores::{AppServices, PanelCache},
    theme::colors,
};

pub struct TimelinePanel {
    services: AppServices,
    layouts: PanelCache<Option<std::rc::Rc<TimelineLayout>>>,
    _subscriptions: Vec<Subscription>,
}

impl TimelinePanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub_engine = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let sub_vp = cx.observe(&services.viewport, |_, _, cx| cx.notify());
        Self {
            services,
            layouts: PanelCache::default(),
            _subscriptions: vec![sub_engine, sub_vp],
        }
    }
}

impl Render for TimelinePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = &self.services.engine.read(cx).engine;
        let tab = engine.active_tab();
        let layout = TimelineLayout::cached(self.layouts.active(engine), tab);
        let exportable =
            tab.session.export_capability() != analyzer_core::ExportCapability::Unavailable;
        // Auto-scroll fixed-width timeline to keep newly selected frame visible.
        if let Some(req) = self.services.engine.read(cx).last_scroll.clone() {
            let consumed = self
                .services
                .viewport
                .read(cx)
                .last_consumed_timeline_scroll_seq
                >= req.seq;
            if !consumed && req.session_id == self.services.engine.read(cx).active_tab().id {
                self.services.viewport.update(cx, |vp, _| {
                    vp.last_consumed_timeline_scroll_seq = req.seq;
                });
                let target = {
                    let tab = self.services.engine.read(cx).active_tab();
                    match req.target {
                        ScrollTarget::TimelineFrame(fid) => layout.frame_position(tab, fid),
                        ScrollTarget::TimelinePacket(pid)
                            if tab.timeline_dimension == TimelineDimension::Packets =>
                        {
                            layout.rows.binary_search(&(pid.0 as usize)).ok()
                        }
                        _ => None,
                    }
                };
                if let Some((x0, x1)) = target.and_then(|i| layout.spans.get(i).copied()) {
                    self.services.viewport.update(cx, |vp, _| {
                        vp.ensure_timeline_item_visible(x0, x1, layout.total_width);
                    });
                }
            }
        }

        let (dimension, type_filter, curve, mark_range, summary_txt, hover_readout) = {
            let store = self.services.engine.read(cx);
            let vp = self.services.viewport.read(cx);
            let tab = store.active_tab();
            let tl = &tab.timeline_model;
            let mark_range = tab.normalized_mark_range();
            let summary_txt = match tab.timeline_dimension {
                TimelineDimension::Frames => format!(
                    "{}/{} frames · {} ms · {} B",
                    layout.rows.len(),
                    tl.frame_items.len(),
                    tab.session.summary.duration_ms,
                    tab.session.summary.total_bytes
                ),
                TimelineDimension::Packets => format!(
                    "{}/{} pkts · {} ms · {} B",
                    layout.rows.len(),
                    tl.packet_items.len(),
                    tab.session.summary.duration_ms,
                    tab.session.summary.total_bytes
                ),
            };
            let hover_readout = vp
                .timeline_hover_idx
                .and_then(|idx| layout.item(tab, idx))
                .map(|item| {
                    format!(
                        "{} · D:{}ms P:{}ms · {} B",
                        item.label, item.dts_ms, item.pts_ms, item.byte_len
                    )
                });
            (
                tab.timeline_dimension,
                tab.timeline_type_filter,
                tab.timeline_curve,
                mark_range,
                summary_txt,
                hover_readout,
            )
        };

        let rendered_lanes: Vec<_> = {
            let store = self.services.engine.read(cx);
            let vp = self.services.viewport.read(cx);
            let tab = store.active_tab();
            let reg = cx.global::<PresenterRegistry>();
            let ctx = TimelineLaneContext {
                layout: &layout,
                services: &self.services,
                engine_store: store,
                tab,
                viewport: vp,
                style: &reg.style,
                mark_range,
            };
            reg.timeline_lanes()
                .into_iter()
                .filter(|lane| lane.is_visible(&ctx))
                .map(|lane| {
                    LaneSlot::new(lane.height(), lane.render(&ctx, window, cx))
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
        let view_customized = enabled_cats < 4 || curve != TimelineCurveOverlay::None;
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
        let svc_export = self.services.clone();
        let svc_clr = self.services.clone();

        div()
            .w_full()
            .h(px(160.))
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
                                    .child({
                                        let btn = Button::new("tl-dim-frames")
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
                                            .selected(dimension == TimelineDimension::Packets)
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
                                    }),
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
                                            .tooltip("Track filters & overlay curve");
                                        if view_customized {
                                            btn.primary()
                                        } else {
                                            btn.outline()
                                        }
                                    })
                                    .content(move |_state, _window, cx| {
                                        let (cur_filter, cur_curve) = {
                                            let tab = svc_view_pop.engine.read(cx).active_tab();
                                            (tab.timeline_type_filter, tab.timeline_curve)
                                        };
                                        let cats = [
                                            (
                                                "tl-chk-video",
                                                "Video",
                                                TimelineItemCategory::Video,
                                                cur_filter.video,
                                            ),
                                            (
                                                "tl-chk-audio",
                                                "Audio",
                                                TimelineItemCategory::Audio,
                                                cur_filter.audio,
                                            ),
                                            (
                                                "tl-chk-config",
                                                "Config",
                                                TimelineItemCategory::Config,
                                                cur_filter.config,
                                            ),
                                            (
                                                "tl-chk-sig",
                                                "Signaling",
                                                TimelineItemCategory::Signaling,
                                                cur_filter.signaling,
                                            ),
                                        ];
                                        let curves = [
                                            ("tl-c-off", "Off", TimelineCurveOverlay::None),
                                            (
                                                "tl-c-br",
                                                "Bitrate",
                                                TimelineCurveOverlay::BitrateKbps,
                                            ),
                                            ("tl-c-dpts", "ΔPTS", TimelineCurveOverlay::DeltaPtsMs),
                                            ("tl-c-cts", "CTS", TimelineCurveOverlay::CtsMs),
                                        ];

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
                                            .child(div().flex().flex_col().gap_1().children(
                                                cats.into_iter().map(|(id, lbl, cat, checked)| {
                                                    let svc = svc_view_pop.clone();
                                                    Checkbox::new(id)
                                                        .xsmall()
                                                        .label(lbl)
                                                        .checked(checked)
                                                        .on_click(move |_checked, w, cx| {
                                                            svc.dispatch(
                                                                AppCommand::ToggleTimelineCategory(
                                                                    cat,
                                                                ),
                                                                Some(w),
                                                                cx,
                                                            );
                                                        })
                                                }),
                                            ))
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
                                                    .children(curves.into_iter().map(
                                                        |(id, lbl, variant)| {
                                                            let svc = svc_view_pop.clone();
                                                            let is_sel = cur_curve == variant;
                                                            let btn = Button::new(id)
                                                                .label(lbl)
                                                                .selected(is_sel)
                                                                .on_click(move |_, w, cx| {
                                                                    svc.dispatch(
                                                                    AppCommand::SetTimelineCurve(
                                                                        variant,
                                                                    ),
                                                                    Some(w),
                                                                    cx,
                                                                );
                                                                });
                                                            if is_sel {
                                                                btn.primary()
                                                            } else {
                                                                btn.outline()
                                                            }
                                                        },
                                                    )),
                                            )
                                    }),
                            )
                            .child(div().text_color(colors::text_muted()).child(summary_txt))
                            .when_some(hover_readout, |el, txt| {
                                el.child(StatusBadge::new(txt).config())
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when_some(mark_range, |el, (s, e)| {
                                el.child(
                                    StatusBadge::new(format!("Range #{s}..#{e} ({}f)", e - s + 1))
                                        .accent(),
                                )
                                .child(
                                    Button::new("tl-export-slice")
                                        .icon(IconName::Download)
                                        .label("Export Slice")
                                        .disabled(!exportable)
                                        .xsmall()
                                        .primary()
                                        .tooltip("Export marked range slice")
                                        .on_click(move |_ev, window, cx| {
                                            svc_export.dispatch(
                                                AppCommand::RequestExportSlice,
                                                Some(window),
                                                cx,
                                            );
                                        }),
                                )
                                .child(
                                    Button::new("tl-mark-clr")
                                        .icon(IconName::X)
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .tooltip_with_action(
                                            "Clear export range",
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
                            })
                            .when(mark_range.is_none(), |el| {
                                el.child(
                                    div()
                                        .text_color(colors::text_muted())
                                        .child("Click overview to seek · Shift+Drag to mark"),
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
                    .child(layout.overview(&self.services, self.services.viewport.read(cx)))
                    .children(rendered_lanes),
            )
    }
}
