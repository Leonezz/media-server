use analyzer_app::{
    AppCommand, ScrollTarget, SessionState, TimelineCurveOverlay, TimelineDimension,
};
use analyzer_app::{TimelineItem, TimelineItemCategory};
use analyzer_core::{EntityAnchor, ExportRange, FrameId};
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
    actions::{ClearMarks, MarkIn, MarkOut},
    presenters::{PresenterRegistry, TimelineLaneContext, timeline::TimelineLayout},
    slots::LaneSlot,
    stores::{
        AppServices, PanelCache,
        viewport::{TIMELINE_ZOOM_MAX, TIMELINE_ZOOM_MIN},
    },
    theme::colors,
};

fn hover_text(item: &TimelineItem) -> String {
    let time = if item.dts_ms == item.pts_ms {
        format!("{} ms", item.pts_ms)
    } else {
        format!("DTS {} · PTS {} ms", item.dts_ms, item.pts_ms)
    };
    // Packet labels already include the packet size.
    if matches!(item.anchor, analyzer_core::EntityAnchor::Packet(_)) {
        format!("{} · {time}", item.label)
    } else {
        format!("{} · {time} · {} B", item.label, item.byte_len)
    }
}

fn timeline_navigation(
    services: &AppServices,
    zoom: f32,
    selection: Option<(f32, f32)>,
    total_width: f32,
    width: f32,
) -> impl IntoElement + use<> {
    let zoom_button = |button: Button, next: f32| {
        let viewport = services.viewport.clone();
        button
            .disabled(total_width == 0. || !(TIMELINE_ZOOM_MIN..=TIMELINE_ZOOM_MAX).contains(&next))
            .on_click(move |_, _, cx| {
                viewport.update(cx, |vp, cx| {
                    vp.zoom_timeline(next, selection, total_width);
                    cx.notify();
                });
            })
    };
    let viewport = services.viewport.clone();
    let reset_hint = if cfg!(target_os = "macos") {
        "Reset timeline to 100% · Pinch or ⌘-scroll to zoom"
    } else {
        "Reset timeline to 100% · Pinch or Ctrl-scroll to zoom"
    };

    div()
        .flex_none()
        .flex()
        .gap_1()
        .items_center()
        .child(
            ButtonGroup::new("timeline-zoom")
                .xsmall()
                .outline()
                .child(zoom_button(
                    Button::new("tl-zoom-out")
                        .icon(IconName::Minus)
                        .tooltip("Zoom timeline out"),
                    ((zoom * 4.).ceil() - 1.) / 4.,
                ))
                .child(zoom_button(
                    Button::new("tl-reset-zoom")
                        .label(format!("{:.0}%", zoom * 100.))
                        .tooltip(reset_hint),
                    1.,
                ))
                .child(zoom_button(
                    Button::new("tl-zoom-in")
                        .icon(IconName::Plus)
                        .tooltip("Zoom timeline in"),
                    ((zoom * 4.).floor() + 1.) / 4.,
                )),
        )
        .child(
            Button::new("tl-locate-selection")
                .xsmall()
                .outline()
                .icon(IconName::LocateFixed)
                .when(width >= 900., |btn| btn.label("Locate"))
                .disabled(selection.is_none())
                .tooltip(if selection.is_some() {
                    "Center selection on timeline"
                } else {
                    "No selected item in this timeline view"
                })
                .on_click(move |_, _, cx| {
                    if let Some(span) = selection {
                        viewport.update(cx, |vp, cx| {
                            vp.center_timeline_item(span, total_width);
                            cx.notify();
                        });
                    }
                }),
        )
}

#[derive(Clone, Copy)]
enum Endpoint {
    In,
    Out,
}

impl Endpoint {
    /// The open side follows the source boundary, including a growing live tail.
    fn destination(self, tab: &SessionState) -> Option<(FrameId, String)> {
        let (start, end) = tab.normalized_mark_range()?;
        let (index, implicit) = match self {
            Self::In => (start, tab.navigation.mark_in.is_none().then_some("Start")),
            Self::Out => (end, tab.navigation.mark_out.is_none().then_some("End")),
        };
        let label = implicit.map_or_else(|| format!("#{index}"), str::to_owned);
        Some((tab.session.frames[index].id, label))
    }

    fn controls(self, tab: &SessionState, services: &AppServices) -> ButtonGroup {
        let (name, command, shortcut): (_, _, &dyn gpui::Action) = match self {
            Self::In => ("In", AppCommand::MarkIn, &MarkIn),
            Self::Out => ("Out", AppCommand::MarkOut, &MarkOut),
        };
        let set = services.clone();
        let hint = match tab.selection.selected_frame {
            Some(id) => format!("Set {name} at frame #{}", id.0),
            None => format!("Select a frame to set {name}"),
        };
        ButtonGroup::new(("tl-endpoint", self as usize))
            .xsmall()
            .child(
                Button::new(("tl-set-mark", self as usize))
                    .outline()
                    .label(name)
                    .disabled(tab.selection.selected_frame.is_none())
                    .tooltip_with_action(hint, shortcut, Some("AnalyzerWorkbench"))
                    .on_click(move |_, window, cx| set.dispatch(command.clone(), Some(window), cx)),
            )
            .when_some(self.destination(tab), |group, (id, label)| {
                let jump = services.clone();
                let hint = if tab.frame_visible(id) {
                    format!("Go to {name} · frame #{}", id.0)
                } else {
                    format!("Go to {name} · frame #{} is hidden by the filter", id.0)
                };
                group.child(
                    Button::new(("tl-jump-mark", self as usize))
                        .outline()
                        .label(label)
                        .tooltip(hint)
                        .on_click(move |_, window, cx| {
                            jump.dispatch(
                                AppCommand::SelectAnchor(EntityAnchor::Frame(id)),
                                Some(window),
                                cx,
                            );
                        }),
                )
            })
    }
}

fn export_hint(requested_start: usize, actual: ExportRange) -> String {
    let start = actual.start_frame;
    let end = actual.end_frame;
    let count = end - start + 1;
    if start < requested_start {
        format!(
            "Export #{start}–#{end} · {count} frames, starting at the keyframe before In #{requested_start}"
        )
    } else if count == 1 {
        format!("Export frame #{start}")
    } else {
        format!("Export #{start}–#{end} · {count} frames")
    }
}

fn mark_controls(
    tab: &SessionState,
    services: &AppServices,
    width: f32,
) -> impl IntoElement + use<> {
    let marked = tab.normalized_mark_range();
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap_1()
        .when(marked.is_none() && width >= 1100., |el| {
            el.child(
                div()
                    .mr_1()
                    .text_color(colors::text_muted())
                    .child("Shift-drag to mark"),
            )
        })
        .child(Endpoint::In.controls(tab, services))
        .child(Endpoint::Out.controls(tab, services))
        .when_some(marked, |el, (start, _)| {
            let export = services.clone();
            let clear = services.clone();
            let actual = tab.effective_export_range();
            let hint = actual.map_or_else(
                || "Slice export unavailable for this source".to_owned(),
                |range| export_hint(start, range),
            );
            el.child(
                Button::new("tl-mark-clr")
                    .icon(IconName::X)
                    .xsmall()
                    .ghost()
                    .compact()
                    .tooltip_with_action("Clear both marks", &ClearMarks, Some("AnalyzerWorkbench"))
                    .on_click(move |_, window, cx| {
                        clear.dispatch(AppCommand::ClearMarks, Some(window), cx);
                    }),
            )
            .child(
                Button::new("tl-export-slice")
                    .icon(IconName::Download)
                    .when(width >= 450., |btn| {
                        let prefix = if width >= 850. { "Export " } else { "" };
                        let label = actual.map_or_else(
                            || "Export".to_owned(),
                            |range| format!("{prefix}#{}–#{}", range.start_frame, range.end_frame),
                        );
                        btn.label(label)
                    })
                    .disabled(actual.is_none())
                    .xsmall()
                    .primary()
                    .tooltip(hint)
                    .on_click(move |_, window, cx| {
                        export.dispatch(AppCommand::RequestExportSlice, Some(window), cx);
                    }),
            )
        })
}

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
        let cache = self.layouts.active(engine);
        let mode_changed = cache
            .as_ref()
            .is_some_and(|layout| layout.mode_changed(tab));
        let layout = TimelineLayout::cached(cache, tab);
        let selected = layout.selected_position(tab);
        let selection = selected.map(|i| layout.spans[i]);
        // Wait for the lane's first measurement before consuming a pending reveal.
        let vp = self.services.viewport.read(cx);
        let width = f32::from(vp.timeline_bounds.get().size.width);
        let reveal = self
            .services
            .engine
            .read(cx)
            .last_scroll
            .as_ref()
            .filter(|req| {
                width > 1.
                    && req.session_id == tab.id
                    && req.seq > vp.last_consumed_timeline_scroll_seq
            })
            .map(|req| {
                let row = match req.target {
                    ScrollTarget::TimelineFrame(fid)
                        if Some(fid) == tab.selection.selected_frame =>
                    {
                        selected
                    }
                    ScrollTarget::TimelineFrame(fid) => layout.frame_position(tab, fid),
                    ScrollTarget::TimelinePacket(pid)
                        if tab.timeline_dimension == TimelineDimension::Packets =>
                    {
                        layout.rows.binary_search(&(pid.0 as usize)).ok()
                    }
                    _ => None,
                };
                (req.seq, row.map(|i| layout.spans[i]))
            });
        if mode_changed || reveal.is_some() {
            self.services.viewport.update(cx, |vp, _| {
                if mode_changed && let Some(span) = selection {
                    vp.center_timeline_item(span, layout.total_width);
                }
                if let Some((seq, target)) = reveal {
                    vp.last_consumed_timeline_scroll_seq = seq;
                    if let Some((x0, x1)) = target {
                        vp.ensure_timeline_item_visible(x0, x1, layout.total_width);
                    }
                }
            });
        }

        let vp = self.services.viewport.read(cx);
        let hover_idx = vp.hovered_timeline_item(&layout.spans, layout.total_width);
        // Keep the canvas stationary while Shift-dragging, even when the first
        // mark makes extra controls appear in a narrow window.
        let stacked = width < 710.;
        let compact = width < 820.;
        let navigation = timeline_navigation(
            &self.services,
            vp.timeline_zoom,
            selection,
            layout.total_width,
            width,
        );
        let tab = self.services.engine.read(cx).active_tab();
        let dimension = tab.timeline_dimension;
        let type_filter = tab.timeline_type_filter;
        let curve = tab.timeline_curve;
        let mark_range = tab.normalized_mark_range();
        let readout = hover_idx
            .and_then(|idx| layout.item(tab, idx))
            .map(hover_text)
            .unwrap_or_else(|| {
                let (total, unit) = match dimension {
                    TimelineDimension::Frames => (tab.timeline_model.frame_items.len(), "frames"),
                    TimelineDimension::Packets => {
                        (tab.timeline_model.packet_items.len(), "packets")
                    }
                };
                let count = if layout.rows.len() == total {
                    total.to_string()
                } else {
                    format!("{}/{total}", layout.rows.len())
                };
                format!(
                    "{count} {unit} · {} ms · {} B",
                    tab.session.summary.duration_ms, tab.session.summary.total_bytes
                )
            });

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
                selected_idx: selected,
                hover_idx,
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
        let summary = div()
            .flex()
            .items_center()
            .gap_2()
            .when(stacked, |el| el.w_full())
            .when(!stacked, |el| el.flex_1().min_w_0())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(if hover_idx.is_some() {
                        colors::text_primary()
                    } else {
                        colors::text_secondary()
                    })
                    .child(readout),
            )
            .child(mark_controls(tab, &self.services, width));

        div()
            .w_full()
            .h(px(if stacked { 188. } else { 160. }))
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
                    .when(stacked, |el| el.flex_col().items_start().gap_1())
                    .when(!stacked, |el| el.items_center().gap_2())
                    .whitespace_nowrap()
                    .text_xs()
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(width >= 900., |el| {
                                el.child(
                                    div()
                                        .text_color(colors::text_secondary())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("Timeline"),
                                )
                            })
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
                                            .when(!compact, |btn| btn.label(view_label))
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
                            .child(navigation),
                    )
                    .child(summary),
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
                    .child(layout.overview(
                        &self.services,
                        self.services.viewport.read(cx),
                        selected,
                    ))
                    .children(rendered_lanes),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::SessionId;
    use analyzer_core::{AnalysisSession, demo};

    #[test]
    fn endpoint_labels_and_seek_targets_distinguish_open_bounds() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        let last = tab.session.frames.last().unwrap().id;
        assert_eq!(Endpoint::In.destination(&tab), None);
        assert_eq!(Endpoint::Out.destination(&tab), None);
        tab.set_mark_in_at(7);
        assert_eq!(
            Endpoint::In.destination(&tab),
            Some((FrameId(7), "#7".into()))
        );
        assert_eq!(Endpoint::Out.destination(&tab), Some((last, "End".into())));
        tab.set_mark_out_at(4);
        assert_eq!(
            Endpoint::In.destination(&tab),
            Some((FrameId(4), "#4".into()))
        );
        assert_eq!(
            Endpoint::Out.destination(&tab),
            Some((FrameId(7), "#7".into()))
        );
        let actual = tab.effective_export_range().unwrap();
        assert_eq!(actual.start_frame, 3);
        assert!(export_hint(4, actual).contains("#3–#7"));
        tab.clear_marks();
        tab.set_mark_out_at(4);
        assert_eq!(
            Endpoint::In.destination(&tab),
            Some((FrameId(0), "Start".into()))
        );
        assert_eq!(
            Endpoint::Out.destination(&tab),
            Some((FrameId(4), "#4".into()))
        );
    }

    #[test]
    fn hover_readout_shows_distinct_times_and_packet_size_once() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        let mut frame = tab.timeline_model.frame_items[0].clone();
        frame.dts_ms = 125;
        frame.pts_ms = 125;
        assert_eq!(
            hover_text(&frame),
            format!("{} · 125 ms · {} B", frame.label, frame.byte_len)
        );
        frame.pts_ms = 170;
        assert!(hover_text(&frame).contains("DTS 125 · PTS 170 ms"));
        let packet = &tab.timeline_model.packet_items[0];
        assert_eq!(
            hover_text(packet).matches('B').count(),
            packet.label.matches('B').count()
        );
    }
}
