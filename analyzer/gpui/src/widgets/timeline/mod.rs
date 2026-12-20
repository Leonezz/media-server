mod clock;
mod media;
use analyzer_app::{AppCommand, ScrollTarget, TimelineCurveOverlay, TimelineDimension};
use analyzer_app::{TimelineItem, TimelineItemCategory};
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
use rust_i18n::t;

use crate::{
    components::slots::LaneSlot,
    design::colors,
    presenters::{PresenterRegistry, TimelineLaneContext, timeline::TimelineLayout},
    stores::{
        AppServices, PanelCache,
        viewport::{TIMELINE_ZOOM_MAX, TIMELINE_ZOOM_MIN},
    },
};

fn hover_text(
    item: &TimelineItem,
    session: &analyzer_core::AnalysisSession,
    curve: TimelineCurveOverlay,
) -> String {
    use analyzer_app::format_micros;
    let timing = item
        .frame_id
        .and_then(|id| analyzer_app::TimingPoint::new(session, id));
    let mut time = if let Some(arrival) = item.packet_arrival(session) {
        t!("timeline_arrival", time = format_micros(arrival)).into_owned()
    } else if let Some(t) = timing.as_ref()
        && let Some(pts) = t.pts
    {
        match t.dts {
            Some(dts) if dts != pts => {
                format!("DTS {} · PTS {}", format_micros(dts), format_micros(pts))
            }
            Some(_) => format_micros(pts),
            None => format!("PTS {}", format_micros(pts)),
        }
    } else {
        t!("stage_no_timestamp").into_owned()
    };
    if curve != TimelineCurveOverlay::None {
        let label = match curve {
            TimelineCurveOverlay::BitrateKbps => "kb/s",
            TimelineCurveOverlay::DeltaPtsMs => "ms ΔPTS",
            TimelineCurveOverlay::CtsMs => "ms CTS",
            TimelineCurveOverlay::None => unreachable!(),
        };
        if let Some(value) = item.curve_value(curve, timing.as_ref()) {
            time.push_str(&format!(" · {value:.2} {label}"));
        } else {
            time.push_str(&format!(" · — {label}"));
        }
    }
    let text = format!("{} · {time} · {} B", item.label(session), item.byte_len);
    match item.severity {
        Some(severity) => format!("{} · {text}", severity.label()),
        None => text,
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
        t!("timeline_reset_mac")
    } else {
        t!("timeline_reset")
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
                        .tooltip(t!("timeline_zoom_out")),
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
                        .tooltip(t!("timeline_zoom_in")),
                    ((zoom * 4.).floor() + 1.) / 4.,
                )),
        )
        .child(
            Button::new("tl-locate-selection")
                .xsmall()
                .outline()
                .icon(IconName::LocateFixed)
                .when(width >= 900., |btn| btn.label(t!("locate_go")))
                .disabled(selection.is_none())
                .tooltip(if selection.is_some() {
                    t!("timeline_center")
                } else {
                    t!("timeline_outside")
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

fn effective_dimension(tab: &analyzer_app::SessionState) -> TimelineDimension {
    match tab.timeline_dimension {
        TimelineDimension::Time if tab.timeline_model.presentation.is_empty() => {
            TimelineDimension::Frames
        }
        dimension => dimension,
    }
}

fn granularity(services: &AppServices, tab: &analyzer_app::SessionState) -> gpui::Div {
    let mut options = vec![];
    if !tab.timeline_model.presentation.is_empty() {
        options.push((t!("locate_time"), TimelineDimension::Time));
    }
    options.push((t!("records_frame_type"), TimelineDimension::Frames));
    if !tab.session.packets.is_empty() {
        options.push((t!("present_packet"), TimelineDimension::Packets));
    }
    let svc = services.clone();
    crate::components::segmented(
        "timeline-scope",
        t!("workbench_timeline"),
        effective_dimension(tab),
        &options,
        move |dim, window, cx| {
            svc.viewport.update(cx, |vp, _| {
                vp.timeline_gesture = None;
                vp.timeline_pointer = None;
            });
            svc.dispatch(AppCommand::SetTimelineDimension(dim), Some(window), cx)
        },
    )
}

pub struct Timeline {
    services: AppServices,
    strip_session: Option<analyzer_app::SessionId>,
    layouts: PanelCache<Option<std::rc::Rc<TimelineLayout>>>,
    clocks: PanelCache<clock::State>,
    interaction: clock::Interaction,
    waveforms: media::Audio,
    pictures: media::Video,
    _subscriptions: Vec<Subscription>,
}

impl Timeline {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            for image in this.pictures.cache.drain().filter_map(|(_, image)| image) {
                cx.drop_image(image, None);
            }
        })
        .detach();
        let sub_play = cx.observe(&services.audio_context, |_, _, cx| cx.notify());
        let sub_engine = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let sub_vp = cx.observe(&services.viewport, |_, _, cx| cx.notify());
        Self {
            services,
            strip_session: None,
            layouts: PanelCache::default(),
            clocks: Default::default(),
            interaction: Default::default(),
            waveforms: Default::default(),
            pictures: Default::default(),
            _subscriptions: vec![sub_engine, sub_vp, sub_play],
        }
    }
}

impl Render for Timeline {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = &self.services.engine.read(cx).engine;
        let tab = engine.active_tab();
        if tab.timeline_dimension == TimelineDimension::Time
            && !tab.timeline_model.presentation.is_empty()
        {
            self.strip_session = None;
            return self.render_clock(window, cx);
        }
        self.interaction.clear();
        let cache = self.layouts.active(engine);
        let mode_changed = self.strip_session != Some(tab.id)
            || cache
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
                    ScrollTarget::TimelineFrame(fid) if Some(fid) == tab.inspected_frame() => {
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
        if width > 1. && (mode_changed || reveal.is_some()) {
            self.strip_session = Some(tab.id);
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

        self.request_media(&layout, window, cx);
        let vp = self.services.viewport.read(cx);
        let hover_idx = vp.hovered_timeline_item(&layout.spans, layout.total_width);
        let compact = width < 820.;
        let navigation = timeline_navigation(
            &self.services,
            vp.timeline_zoom,
            selection,
            layout.total_width,
            width,
        );
        let tab = self.services.engine.read(cx).active_tab();
        let dimension = effective_dimension(tab);
        let type_filter = tab.timeline_type_filter;
        let curve = tab.timeline_curve;
        let draft = vp.timeline_gesture.and_then(|g| g.preview(tab));
        let mark_range = draft.or_else(|| tab.frame_range());
        let readout = hover_idx
            .and_then(|idx| layout.item(tab, idx))
            .map(|item| hover_text(item, &tab.session, curve))
            .unwrap_or_else(|| {
                let (total, unit) = match dimension {
                    TimelineDimension::Time | TimelineDimension::Frames => (
                        tab.timeline_model.frame_items.len(),
                        t!("records_frame_type"),
                    ),
                    TimelineDimension::Packets => {
                        (tab.timeline_model.packet_items.len(), t!("present_packet"))
                    }
                };
                let count = if layout.rows.len() == total {
                    total.to_string()
                } else {
                    format!("{}/{total}", layout.rows.len())
                };
                if !tab.session.has_decode_clock() {
                    return format!(
                        "{count} {unit} · {}",
                        crate::components::bytes(tab.session.summary.total_bytes)
                    );
                }
                format!(
                    "{count} {unit} · {} {} · {}",
                    if tab.session.format.layout() == analyzer_core::RecordLayout::Samples {
                        t!("overview_duration")
                    } else {
                        t!("overview_dts_span")
                    },
                    crate::components::duration(tab.session.summary.duration_ms),
                    crate::components::bytes(tab.session.summary.total_bytes)
                )
            });

        let readout = if let Some(item) = hover_idx
            .and_then(|i| layout.item(tab, i))
            .filter(|item| item.category == TimelineItemCategory::Audio)
            && let Some(id) = item.frame_id
        {
            if dimension == TimelineDimension::Frames {
                format!("{readout} · {}", self.waveforms.hint(id))
            } else {
                t!("timeline_packet_bytes", position = readout).into_owned()
            }
        } else {
            readout
        };
        let readout = if let Some((a, b)) = draft {
            t!("timeline_range", first = a, last = b, count = b - a + 1).into_owned()
        } else if hover_idx.is_some() && width >= 1060. {
            t!("timeline_select", position = readout).into_owned()
        } else {
            readout
        };
        let rendered_lanes: Vec<_> = {
            let store = self.services.engine.read(cx);
            let vp = self.services.viewport.read(cx);
            let tab = store.active_tab();
            let reg = cx.global::<PresenterRegistry>();
            let ctx = TimelineLaneContext {
                layout: &layout,
                services: &self.services,
                pictures: &self.pictures.cache,
                audio: &self.waveforms.cache,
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
            TimelineCurveOverlay::None => "".into(),
            TimelineCurveOverlay::BitrateKbps => t!("timeline_bitrate"),
            TimelineCurveOverlay::DeltaPtsMs => "ΔPTS".into(),
            TimelineCurveOverlay::CtsMs => "CTS".into(),
        };
        let view_customized = enabled_cats < 4 || curve != TimelineCurveOverlay::None;
        let view_label = if enabled_cats < 4 {
            t!("timeline_visible", count = enabled_cats).into_owned()
        } else if curve != TimelineCurveOverlay::None {
            t!("timeline_overlay", overlay = curve_short).into_owned()
        } else {
            t!("workbench_show").into_owned()
        };

        let svc_view_pop = self.services.clone();
        let readout = div()
            .flex_1()
            .min_w_0()
            .text_right()
            .truncate()
            .text_color(if hover_idx.is_some() {
                colors::text_primary()
            } else {
                colors::text_secondary()
            })
            .child(readout);

        div()
            .w_full()
            .h(px(168.))
            .flex_none()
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
                    .gap_3()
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
                                        .child(t!("workbench_timeline")),
                                )
                            })
                            .child(granularity(&self.services, tab))
                            .child(
                                Popover::new("tl-view-popover")
                                    .anchor(Anchor::TopLeft)
                                    .trigger({
                                        let btn = Button::new("tl-view-trigger")
                                            .icon(IconName::SlidersHorizontal)
                                            .when(!compact, |btn| btn.label(view_label))
                                            .dropdown_caret(true)
                                            .xsmall()
                                            .tooltip(t!("timeline_options"));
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
                                                t!("action_video"),
                                                TimelineItemCategory::Video,
                                                cur_filter.video,
                                            ),
                                            (
                                                "tl-chk-audio",
                                                t!("action_audio"),
                                                TimelineItemCategory::Audio,
                                                cur_filter.audio,
                                            ),
                                            (
                                                "tl-chk-config",
                                                t!("map_config"),
                                                TimelineItemCategory::Config,
                                                cur_filter.config,
                                            ),
                                            (
                                                "tl-chk-sig",
                                                t!("present_signaling"),
                                                TimelineItemCategory::Signaling,
                                                cur_filter.signaling,
                                            ),
                                        ];
                                        let curves = [
                                            (
                                                "tl-c-off",
                                                t!("open_close"),
                                                TimelineCurveOverlay::None,
                                            ),
                                            (
                                                "tl-c-br",
                                                t!("timeline_bitrate"),
                                                TimelineCurveOverlay::BitrateKbps,
                                            ),
                                            (
                                                "tl-c-dpts",
                                                "ΔPTS".into(),
                                                TimelineCurveOverlay::DeltaPtsMs,
                                            ),
                                            ("tl-c-cts", "CTS".into(), TimelineCurveOverlay::CtsMs),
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
                                                    .child(t!("filter_bar_show_track")),
                                            )
                                            .child(div().flex().flex_col().gap_1().children(
                                                cats.into_iter().map(|(id, lbl, cat, checked)| {
                                                    let svc = svc_view_pop.clone();
                                                    Checkbox::new(id)
                                                        .xsmall()
                                                        .label(gpui::SharedString::from(lbl))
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
                                                    .child(t!("timeline_curve")),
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
                    .when_some(mark_range.filter(|_| draft.is_none()), |el, (a, b)| {
                        let svc = self.services.clone();
                        el.child(
                            Button::new("clear-timeline-range")
                                .xsmall()
                                .outline()
                                .icon(IconName::X)
                                .when(!compact, |bttn| bttn.label(format!("#{a}–#{b}")))
                                .accessibility_label(
                                    t!("timeline_clear_range", first = a, last = b).into_owned(),
                                )
                                .tooltip(t!("timeline_clear"))
                                .on_click(move |_, w, cx| {
                                    svc.dispatch(AppCommand::ClearRange, Some(w), cx)
                                }),
                        )
                    })
                    .child(readout),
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
    use analyzer_app::build_timeline_model;
    use analyzer_inputs::demo;

    #[test]
    fn hover_readout_shows_distinct_times_and_packet_size_once() {
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let mut session = session;
        session.frames[0].dts_ms = 125;
        session.frames[0].pts_ms = 125;
        session.frames[0].cts_ms = 0;
        let model = build_timeline_model(&session);
        let mut frame = model.frame_items[0].clone();
        let text = |item: &TimelineItem, session: &analyzer_core::AnalysisSession| {
            hover_text(item, session, TimelineCurveOverlay::None)
        };
        assert_eq!(
            text(&frame, &session),
            format!("{} · 125 ms · {} B", frame.label(&session), frame.byte_len)
        );
        session.frames[0].pts_ms = 170;
        session.frames[0].cts_ms = 45;
        assert!(text(&frame, &session).contains("DTS 125 ms · PTS 170 ms"));
        frame.severity = Some(analyzer_core::DiagnosticSeverity::Warning);
        assert!(text(&frame, &session).starts_with("WARN · "));
        let packet = &model.packet_items[0];
        assert_eq!(
            text(packet, &session)
                .matches(&format!("{} B", packet.byte_len))
                .count(),
            1
        );
    }
}
