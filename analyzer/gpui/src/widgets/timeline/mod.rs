mod clock;
mod media;
use std::{cell::Cell, rc::Rc};

use analyzer_app::{AppCommand, ScrollTarget, TimelineCurveOverlay, TimelineDimension};
use analyzer_app::{TimelineItem, TimelineItemCategory};
use gpui::{
    Anchor, Bounds, Context, Div, IntoElement, ParentElement, Pixels, Point, Render, Size,
    StatefulInteractiveElement as _, Styled, Subscription, Window, assets::IconName, div, point,
    prelude::FluentBuilder, px, size,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    checkbox::Checkbox,
    popover::Popover,
    scroll::{Scrollbar, ScrollbarHandle, ScrollbarMode},
    separator::Separator,
    tooltip::Tooltip,
};
use rust_i18n::t;

use crate::{
    components::slots::LaneSlot,
    design::{colors, metrics},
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
                        .w(metrics().small * 4.)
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

fn timeline_toolbar(services: &AppServices, tab: &analyzer_app::SessionState) -> Div {
    let mut options = vec![];
    if !tab.timeline_model.presentation.is_empty() {
        options.push((t!("locate_time"), TimelineDimension::Time));
    }
    options.push((t!("records_frame_type"), TimelineDimension::Frames));
    if !tab.session.packets.is_empty() {
        options.push((t!("present_packet"), TimelineDimension::Packets));
    }
    let svc = services.clone();
    let scope = crate::components::segmented(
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
    );
    div()
        .w_full()
        .h(metrics().row + px(10.))
        .px_3()
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .whitespace_nowrap()
        .text_xs()
        .child(scope)
}

/// Both axes use the kit's pointer capture and thumb geometry. The handle
/// reports a fraction of the *scrollable distance*, never a selection.
#[derive(Clone)]
struct TimelineScroll {
    viewport: Pixels,
    content: Pixels,
    position: f32,
    pending: Rc<Cell<Option<f32>>>,
}

impl ScrollbarHandle for TimelineScroll {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        Bounds::new(Point::default(), size(self.viewport, Scrollbar::width()))
    }

    fn content_size(&self) -> Size<Pixels> {
        size(self.content, Scrollbar::width())
    }

    fn offset(&self) -> Point<Pixels> {
        let progress = self.pending.get().unwrap_or(self.position);
        point((self.viewport - self.content) * progress, px(0.))
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        let travel = self.content - self.viewport;
        if travel > px(0.) {
            self.pending.set(Some((-offset.x / travel).clamp(0., 1.)));
        }
    }
}

#[derive(Default)]
struct ScrollTrack {
    owner: Option<(
        crate::stores::ViewRevision,
        TimelineDimension,
        analyzer_app::TimelineTypeFilter,
    )>,
    generation: usize,
    pending: Rc<Cell<Option<f32>>>,
}

impl ScrollTrack {
    fn take(&mut self, tab: &analyzer_app::SessionState) -> Option<f32> {
        let revision = crate::stores::ViewRevision::new(tab);
        let axis = effective_dimension(tab);
        let filter = tab.timeline_type_filter;
        if !self.owner.is_some_and(|(old, previous, categories)| {
            previous == axis && categories == filter && (old == revision || old.can_append_to(tab))
        }) {
            // A late release from an old source must not scroll a new one.
            self.generation = self.generation.wrapping_add(1);
            self.pending = Rc::default();
        }
        self.owner = Some((revision, axis, filter));
        self.pending.take()
    }

    fn render(&self, width: f32, content: f32, position: f32) -> Div {
        horizontal_scroll(
            "timeline-pan",
            self.generation,
            self.pending.clone(),
            width,
            content,
            position,
        )
    }
}

/// Use the same normalized scroll position and pointer capture on the
/// presentation axis and on the independently browsable timing columns.
pub(crate) fn horizontal_scroll(
    id: &'static str,
    generation: usize,
    pending: Rc<Cell<Option<f32>>>,
    width: f32,
    content: f32,
    position: f32,
) -> Div {
    let scrollable = width > 0. && content > width;
    let handle = TimelineScroll {
        viewport: px(width),
        content: px(content),
        position,
        pending,
    };
    let hint = if scrollable {
        t!("timeline_scroll")
    } else {
        t!("timeline_scroll_fit")
    };
    let strip = crate::components::readout(id, hint.clone())
        .relative()
        .size_full()
        .tooltip(move |w, cx| Tooltip::new(gpui::SharedString::from(hint.clone())).build(w, cx))
        .when(scrollable, |el| {
            el.child(
                Scrollbar::horizontal(&handle)
                    .id((id, generation))
                    .viewport_from_layout()
                    .mode(ScrollbarMode::Always)
                    .styles(|s| {
                        s.thumb(|t| t.bg(colors::text_muted()).radius(px(5.)))
                            .thumb_hover(|t| t.bg(colors::accent()).radius(px(5.)))
                            .thumb_active(|t| t.bg(colors::accent()).radius(px(5.)))
                    }),
            )
        })
        .when(!scrollable, |el| {
            el.flex()
                .items_center()
                .child(div().w_full().h(px(3.)).rounded_full().bg(colors::border()))
        });
    div()
        .w_full()
        .flex_none()
        .h(Scrollbar::width())
        .child(strip)
}

fn timeline_height(window: &Window) -> Pixels {
    let min = metrics().row + px(118.);
    if window.viewport_size().height < px(780.) {
        min
    } else {
        min.max(px(185.))
    }
}

pub struct Timeline {
    services: AppServices,
    track: ScrollTrack,
    strip_session: Option<analyzer_app::SessionId>,
    layouts: PanelCache<Option<std::rc::Rc<TimelineLayout>>>,
    clocks: PanelCache<clock::State>,
    interaction: clock::Interaction,
    waveforms: media::Audio,
    waveform_program: Option<analyzer_app::AudioTrackProgram>,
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
        let sub_video = cx.observe(&services.video_preview, |_, _, cx| cx.notify());
        let sub_engine = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let sub_vp = cx.observe(&services.viewport, |_, _, cx| cx.notify());
        Self {
            services,
            track: ScrollTrack::default(),
            strip_session: None,
            layouts: PanelCache::default(),
            clocks: Default::default(),
            interaction: Default::default(),
            waveforms: Default::default(),
            waveform_program: None,
            pictures: Default::default(),
            _subscriptions: vec![sub_engine, sub_vp, sub_play, sub_video],
        }
    }
}

impl Render for Timeline {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let engine = &self.services.engine.read(cx).engine;
        let tab = engine.active_tab();
        let pan = self.track.take(tab);
        if tab.timeline_dimension == TimelineDimension::Time
            && !tab.timeline_model.presentation.is_empty()
        {
            self.strip_session = None;
            return self.render_clock(pan, window, cx);
        }
        self.interaction.clear();
        let cache = self.layouts.active(engine);
        let mode_changed = self.strip_session != Some(tab.id)
            || cache
                .as_ref()
                .is_some_and(|layout| layout.mode_changed(tab));
        let layout = TimelineLayout::cached(cache, tab);
        let playing = self.services.video_preview.read(cx).shown();
        let selected = match playing {
            Some(step) => layout.frame_position(tab, step.id),
            None => layout.selected_position(tab),
        };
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
        if width > 1. && (mode_changed || reveal.is_some() || pan.is_some() || playing.is_some()) {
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
                if playing.is_some()
                    && let Some((x0, x1)) = selection
                {
                    vp.ensure_timeline_item_visible(x0, x1, layout.total_width);
                }
                if let Some(fraction) = pan {
                    vp.timeline_scroll_x =
                        (layout.total_width * vp.timeline_zoom - width).max(0.) * fraction;
                    vp.timeline_gesture = None;
                    vp.timeline_pointer = None;
                }
            });
        }

        self.request_media(&layout, window, cx);
        let vp = self.services.viewport.read(cx);
        let hover_idx = vp.hovered_timeline_item(&layout.spans, layout.total_width);
        let content = layout.total_width * vp.timeline_zoom;
        let position = vp.timeline_scroll(layout.total_width) / (content - width).max(f32::EPSILON);
        let track = self.track.render(width, content, position);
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
            .h(timeline_height(window))
            .flex_none()
            .bg(colors::deck())
            .border_t_1()
            .border_color(colors::border())
            .flex()
            .flex_col()
            .child(
                timeline_toolbar(&self.services, tab)
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_2()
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
                    .mx_3()
                    .mb(px(4.))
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
                    .children(rendered_lanes)
                    .child(track),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::build_timeline_model;
    use analyzer_inputs::demo;

    #[test]
    fn scrollbar_maps_travel_to_viewport_without_selecting_a_record() {
        let mut handle = TimelineScroll {
            viewport: px(800.),
            content: px(4000.),
            position: 0.25,
            pending: Rc::default(),
        };
        assert_eq!(handle.offset().x, px(-800.));
        for (offset, expected) in [(80., 0.), (-1600., 0.5), (-3320., 1.)] {
            handle.set_offset(point(px(offset), px(0.)));
            assert_eq!(handle.pending.take(), Some(expected));
        }
        handle.content = handle.viewport;
        handle.set_offset(point(px(-100.), px(0.)));
        assert_eq!(handle.pending.take(), None);
    }

    #[test]
    fn scroll_requests_stay_on_the_same_axis_and_filter() {
        use analyzer_app::{SessionId, SessionState};
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        let mut track = ScrollTrack::default();
        tab.timeline_dimension = TimelineDimension::Frames;
        assert_eq!(track.take(&tab), None);
        let old = track.pending.clone();
        old.set(Some(0.4));
        assert_eq!(track.take(&tab), Some(0.4));
        old.set(Some(0.8));
        tab.timeline_dimension = TimelineDimension::Packets;
        assert_eq!(track.take(&tab), None);
        old.set(Some(0.9));
        assert_eq!(track.take(&tab), None);
        track.pending.set(Some(1.));
        tab.timeline_type_filter.audio = false;
        assert_eq!(track.take(&tab), None);
    }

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
