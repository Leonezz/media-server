//! Shared time controls. The same record anchors power the time plot, the
//! detailed filmstrip, and the virtual record list. Only a completed gesture
//! enters the application reducer.
mod axis;
mod plot;

use std::borrow::Cow;
use std::{cell::Cell, rc::Rc};

use analyzer_app::{AppCommand, PresentationLanes, SessionId, SessionState};
use analyzer_core::{EntityAnchor, FrameId};
use gpui::{
    Bounds, Context, Div, InteractiveElement as _, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, Point, ScrollDelta, ScrollEvent,
    StatefulInteractiveElement as _, Styled as _, Window, assets::IconName, canvas, div,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    scroll::{Scrollbar, ScrollbarMode},
};
use rust_i18n::t;

use super::{Timeline, timeline_toolbar};
use crate::{components::bytes, design::colors};
use axis::{Span, display_time};
use plot::{Overlay, Plot};

#[derive(Default)]
pub(super) struct State {
    view: Option<Span>,
    last: Option<i64>,
    plot: Option<Rc<Plot>>,
    tracks: gpui::ScrollHandle,
}

#[derive(Clone, Copy, PartialEq)]
struct Cursor {
    time: i64,
    audio: Option<usize>,
}
impl Cursor {
    fn target(self, tab: &SessionState) -> Option<EntityAnchor> {
        let lanes = tab.presentation_lanes();
        let lane = match self.audio {
            Some(row) => *lanes.audio.get(row)?,
            None => lanes.video?,
        };
        match lane.hit(self.time) {
            Some(p) => tab.frame_visible(p.id).then_some(EntityAnchor::Frame(p.id)),
            None if self.audio.is_some() => Some(EntityAnchor::TrackTime {
                track: lane.id,
                pts_us: self.time,
            }),
            None => None,
        }
    }

    fn command(self, tab: &SessionState) -> Option<AppCommand> {
        let anchor = self.target(tab)?;
        if self.audio.is_none()
            && let Some(point) = tab.presentation_lanes().video?.hit(self.time)
            && point.display.is_some()
        {
            return point.video_step(&tab.session)?.command(&tab.session);
        }
        Some(if matches!(anchor, EntityAnchor::TrackTime { .. }) {
            AppCommand::OpenInView {
                view: analyzer_app::AnalysisView::Audio,
                anchor,
            }
        } else {
            AppCommand::SelectAnchor(anchor)
        })
    }
}

#[derive(Clone, Copy)]
struct Press {
    time: i64,
    x: f32,
    extend: bool,
}

#[derive(Default)]
pub(super) struct Interaction {
    id: Option<SessionId>,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    hover: Option<Cursor>,
    down: Option<Press>,
    drag: Option<(i64, i64)>,
}

impl Interaction {
    pub(super) fn clear(&mut self) -> bool {
        let had = self.down.is_some();
        self.down = None;
        self.drag = None;
        self.hover = None;
        had
    }
}

#[derive(Clone, Copy)]
struct Scale {
    total: Span,
    window: Span,
    rows: plot::Rows,
}

impl Scale {
    fn fraction(self, bounds: Bounds<Pixels>, p: Point<Pixels>) -> f32 {
        let width = (f32::from(bounds.size.width) - plot::LEGEND - plot::RIGHT).max(1.);
        ((f32::from(p.x - bounds.origin.x) - plot::LEGEND) / width).clamp(0., 1.)
    }
    fn cursor(self, bounds: Bounds<Pixels>, p: Point<Pixels>) -> Option<Cursor> {
        let x = f32::from(p.x - bounds.origin.x);
        if x < plot::LEGEND || x > f32::from(bounds.size.width) - plot::RIGHT {
            return None;
        }
        let fraction = self.fraction(bounds, p);
        let y = f32::from(p.y - bounds.origin.y);
        let h = f32::from(bounds.size.height);
        if y < plot::RULER || y >= h {
            return None;
        }
        let audio = self.rows.audio_at(y, h);
        Some(Cursor {
            audio,
            time: self.window.at(fraction),
        })
    }
}

fn selected_time(tab: &SessionState, lanes: &PresentationLanes<'_>) -> Option<i64> {
    let (track, time) = tab.presentation_position()?;
    lanes
        .video
        .into_iter()
        .chain(lanes.audio.iter().copied())
        .any(|lane| lane.id == track)
        .then_some(time)
}

fn selected_range(tab: &SessionState) -> Option<(i64, i64)> {
    let (start, end) = tab.frame_range()?;
    if let Some(range) = tab.navigation.selected_times {
        return Some(range);
    }
    let at = |index| {
        tab.session
            .frame_time(FrameId(index as u32))
            .map(|t| t.micros())
    };
    Some((at(start)?, at(end)?))
}

impl Timeline {
    pub(crate) fn cancel_time_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let result = self.interaction.clear();
        if result {
            cx.notify();
        }
        result
    }

    fn time_view(&mut self, scale: Scale, range: Span, cx: &mut Context<Self>) {
        let engine = &self.services.engine.read(cx).engine;
        let view = self.clocks.active(engine);
        view.view = (range != scale.total).then_some(range);
        self.interaction.clear();
        cx.notify();
    }

    fn hover_time(&self, tab: &SessionState, p: Cursor) -> String {
        let time = display_time(p.time);
        let id = match p.target(tab) {
            Some(EntityAnchor::Frame(id)) => id,
            Some(EntityAnchor::TrackTime { .. }) => {
                return t!("timeline_gap", position = time).into_owned();
            }
            _ => return t!("timeline_none", position = time).into_owned(),
        };
        let Some(item) = tab.timeline_model.frame_items.get(id.0 as usize) else {
            return time;
        };
        let pts = tab
            .session
            .frame_time(id)
            .map(|t| display_time(t.micros()))
            .unwrap_or_else(|| time.clone());
        let mut s = format!(
            "{}   ·   PTS {pts}   ·   {}",
            item.label(&tab.session),
            bytes(item.byte_len)
        );
        if p.audio.is_some() && self.waveforms.cache.contains_key(&id) {
            s.push_str("   ·   ");
            s.push_str(&self.waveforms.hint(id));
        }
        if pts != time {
            s.push_str(&t!("timeline_pointer", time = time));
        }
        s
    }

    pub(super) fn render_clock(
        &mut self,
        pan: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let engine = &self.services.engine.read(cx).engine;
        let tab = engine.active_tab();
        if self.interaction.id != Some(tab.id) {
            self.interaction.clear();
            self.interaction.id = Some(tab.id);
        }
        let lanes = tab.presentation_lanes();
        let bar = timeline_toolbar(&self.services, tab);
        let rows = plot::Rows {
            video: lanes.video.is_some(),
            audio: lanes.audio.len(),
        };
        // Even on a short screen show the first two audio lanes in full.
        // More tracks scroll vertically within the deck.
        let visible = plot::Rows {
            audio: rows.audio.min(2),
            ..rows
        };
        let min_height =
            crate::design::metrics().row + px(11. + visible.min_height()) + Scrollbar::width();
        let body = div()
            .h(super::timeline_height(window).max(min_height))
            .w_full()
            .flex()
            .flex_col()
            .flex_none()
            .bg(colors::deck())
            .border_t_1()
            .border_color(colors::border());
        let Some(total) = lanes.extent().map(Span::from) else {
            let svc = self.services.clone();
            return body.child(
                bar.child(t!("timeline_hidden")).child(
                    Button::new("clock-show")
                        .small()
                        .outline()
                        .label(t!("filter_bar_show_track"))
                        .on_click(move |_, w, cx| {
                            for kind in [
                                analyzer_app::TimelineItemCategory::Video,
                                analyzer_app::TimelineItemCategory::Audio,
                            ] {
                                if !svc
                                    .engine
                                    .read(cx)
                                    .active_tab()
                                    .timeline_type_filter
                                    .matches(kind)
                                {
                                    svc.dispatch(
                                        AppCommand::ToggleTimelineCategory(kind),
                                        Some(w),
                                        cx,
                                    );
                                }
                            }
                            svc.dispatch(AppCommand::ClearFilter, Some(w), cx);
                        }),
                ),
            );
        };
        let playing = self
            .services
            .video_preview
            .read(cx)
            .shown()
            .and_then(|p| p.at)
            .or_else(|| self.services.audio_context.read(cx).playback_time_us(cx));
        let cursor = playing.or_else(|| selected_time(tab, &lanes));
        let state = self.clocks.active(engine);
        let mut span = state.view.map_or(total, |range| range.within(total));
        if let Some(fraction) = pan {
            span = span.scroll_to(total, fraction);
            state.view = (span != total).then_some(span);
            self.interaction.clear();
        }
        if state.last != cursor && self.interaction.down.is_none() {
            state.last = cursor;
            if let Some(time) = cursor
                && !span.contains(time)
            {
                span = span.center(total, time);
                state.view = Some(span);
            }
        }
        let scale = Scale {
            total,
            window: span,
            rows,
        };
        let tracks = state.tracks.clone();
        let plot = Plot::cached(&mut state.plot, tab, &lanes, span);
        let ids = plot.audio.iter().map(|p| p.id).collect::<Vec<_>>();
        let drag = self.interaction.drag;
        let hover = self.interaction.hover;
        let range = drag.or_else(|| selected_range(tab));
        let playhead = cursor;
        let focus = playhead
            .filter(|&p| span.contains(p))
            .map_or(0.5, |p| span.fraction(p));
        let readout = if let Some((a, b)) = drag {
            t!(
                "timeline_drag",
                start = display_time(a.min(b)),
                end = display_time(a.max(b))
            )
            .into_owned()
        } else if let Some(p) = hover {
            if p.audio.is_none()
                && let Some(total) = plot.column_summary(p.time)
            {
                let at = display_time(p.time);
                match p.target(tab) {
                    Some(EntityAnchor::Frame(id)) => {
                        format!("{at} · #{id}   /   {total}", id = id.0)
                    }
                    _ => format!("{at}   /   {total}"),
                }
            } else {
                self.hover_time(tab, p)
            }
        } else if let Some(time) = playhead {
            format!("{}   /   {}", display_time(time), display_time(total.end))
        } else {
            format!("{} – {}", display_time(span.start), display_time(span.end))
        };
        let bounds = self.interaction.bounds.clone();
        let width =
            f32::from(bounds.get().size.width) / crate::design::current().text_size.factor();
        let zoom = total.duration() as f64 / span.duration() as f64;
        let local = lanes
            .video
            .or(lanes.audio.first().copied())
            .is_some_and(|t| t.local_clock);
        let control = |id: &'static str, icon, hint: Cow<'static, str>, range: Span| {
            Button::new(id)
                .icon(icon)
                .xsmall()
                .outline()
                .tooltip(hint.clone())
                .accessibility_label(hint)
                .disabled(range == span)
                .on_click(cx.listener(move |this, _, _, cx| this.time_view(scale, range, cx)))
        };
        let zoom_text = if zoom < 10. {
            format!("{zoom:.1}×")
        } else {
            format!("{zoom:.0}×")
        };
        let bar = bar
            .border_b_1()
            .border_color(colors::border())
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_color(colors::text_primary())
                    .child(readout),
            )
            .when(width > 1020. && lanes.video.is_some(), |el| {
                el.children(
                    plot::groups()
                        .into_iter()
                        .filter(|(group, _, _)| {
                            plot.video.columns.iter().any(|bar| bar.bytes(*group) > 0)
                        })
                        .map(|(_, kind, caption)| {
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_color(colors::text_secondary())
                                .child(div().size(px(8.)).rounded(px(2.)).bg(colors::picture(kind)))
                                .child(caption)
                        }),
                )
            })
            .when(width > 1060. && range.is_none(), |el| {
                el.child(div().text_color(colors::text_muted()).child(if local {
                    t!("timeline_local")
                } else if plot.video.interval_us.is_some() {
                    t!("timeline_summed")
                } else {
                    t!("timeline_export")
                }))
            })
            .when(plot.audio_coverage(), |el| {
                let near = cursor.unwrap_or(span.at(0.5));
                let view =
                    Span::from(near.saturating_sub(5_000_000)..near.saturating_add(5_000_000))
                        .within(total);
                el.child(
                    Button::new("timeline-wave")
                        .xsmall()
                        .outline()
                        .label(t!("timeline_waveform"))
                        .disabled(span == view)
                        .tooltip(t!("timeline_waveform_hint"))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.time_view(scale, view, cx)),
                        ),
                )
            })
            .when_some(
                tab.frame_range().filter(|_| drag.is_none()),
                |el, (a, b)| {
                    let svc = self.services.clone();
                    let clear = self.services.clone();
                    let available = crate::layout::export_dialog::available(tab);
                    el.child(
                        Button::new("clock-range")
                            .xsmall()
                            .outline()
                            .label(format!("#{a}–#{b}"))
                            .disabled(!available)
                            .tooltip(t!("timeline_export_hint"))
                            .on_click(move |_, w, cx| {
                                svc.dispatch(AppCommand::RequestExportSlice, Some(w), cx)
                            }),
                    )
                    .child(
                        Button::new("clock-clear")
                            .icon(IconName::X)
                            .xsmall()
                            .ghost()
                            .tooltip(t!("action_clear_range"))
                            .accessibility_label(
                                t!("timeline_clear_range", first = a, last = b).into_owned(),
                            )
                            .on_click(move |_, w, cx| {
                                clear.dispatch(AppCommand::ClearRange, Some(w), cx)
                            }),
                    )
                },
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .flex_none()
                    .child(control(
                        "clock-minus",
                        IconName::Minus,
                        t!("timeline_zoom_out"),
                        span.zoom(total, 0.5, focus),
                    ))
                    .child(
                        Button::new("clock-fit")
                            .xsmall()
                            .ghost()
                            .min_w(crate::design::metrics().small * 4.5)
                            .label(zoom_text)
                            .tooltip(t!("timeline_fit"))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.time_view(scale, total, cx)),
                            ),
                    )
                    .child(control(
                        "clock-plus",
                        IconName::Plus,
                        t!("timeline_zoom_in"),
                        span.zoom(total, 2., focus),
                    ))
                    .child(control(
                        "clock-center",
                        IconName::LocateFixed,
                        t!("timeline_center_frame"),
                        cursor.map_or(span, |t| span.center(total, t)),
                    )),
            );
        let overlay = Overlay {
            playhead,
            range,
            hover: hover.map(|p| p.time),
            selected: tab.media_track(analyzer_core::TrackKind::Audio),
            audio: plot.audio_bars(&self.waveforms.cache),
        };
        let width = (f32::from(bounds.get().size.width) - plot::LEGEND - plot::RIGHT).max(0.);
        let track = self
            .track
            .render(width, width * zoom as f32, span.scroll_position(total));
        self.schedule_media(&ids, &[], window, cx);
        body.child(bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(
                        div()
                            .id("time-tracks")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&tracks)
                            .child(self.clock_canvas(scale, plot, overlay, cx)),
                    )
                    .child(
                        Scrollbar::vertical(&tracks)
                            .id("time-tracks-scroll")
                            .mode(ScrollbarMode::Always),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex_none()
                    .pl(px(plot::LEGEND))
                    .pr(px(plot::RIGHT))
                    .child(track),
            )
    }

    fn clock_canvas(
        &self,
        scale: Scale,
        plot: Rc<Plot>,
        overlay: Overlay,
        cx: &mut Context<Self>,
    ) -> impl gpui::IntoElement + use<> {
        let bounds = self.interaction.bounds.clone();
        div()
            .id("presentation-time")
            .role(gpui::Role::Group)
            .aria_label(plot.description())
            .h_full()
            .min_h(px(scale.rows.min_height()))
            .flex_none()
            .w_full()
            .overflow_hidden()
            .cursor_pointer()
            .on_hover(cx.listener(|this, inside, _, cx| {
                if !*inside && this.interaction.hover.take().is_some() {
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                let ui = &mut this.interaction;
                let cursor = scale.cursor(ui.bounds.get(), ev.position);
                if ev.pressed_button == Some(MouseButton::Left) {
                    if let Some(start) = ui.down
                        && let Some(p) = cursor
                        && (start.extend || (f32::from(ev.position.x) - start.x).abs() >= 3.)
                    {
                        ui.drag = Some((start.time, p.time));
                    }
                } else {
                    ui.down = None;
                    ui.drag = None;
                }
                if cursor != ui.hover {
                    ui.hover = cursor;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    let ui = &mut this.interaction;
                    let Some(p) = scale.cursor(ui.bounds.get(), ev.position) else {
                        return;
                    };
                    let tab = this.services.engine.read(cx).active_tab();
                    let start = ev
                        .modifiers
                        .shift
                        .then(|| selected_time(tab, &tab.presentation_lanes()))
                        .flatten();
                    ui.down = Some(Press {
                        time: start.unwrap_or(p.time),
                        x: ev.position.x.into(),
                        extend: start.is_some(),
                    });
                    ui.drag = start.map(|s| (s, p.time));
                    ui.hover = Some(p);
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseUpEvent, w, cx| {
                    let ui = &mut this.interaction;
                    let Some(press) = ui.down.take() else {
                        return;
                    };
                    let drag = ui.drag.take();
                    if let Some(p) = scale.cursor(ui.bounds.get(), ev.position) {
                        let tab = this.services.engine.read(cx).active_tab();
                        let command = if drag.is_some()
                            || press.extend
                            || (f32::from(ev.position.x) - press.x).abs() >= 3.
                        {
                            Some(AppCommand::SelectTimeRange(press.time, p.time))
                        } else {
                            p.command(tab)
                        };
                        if let Some(command) = command {
                            this.services.dispatch(command, Some(w), cx);
                        }
                    }
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.cancel_time_drag(cx);
                }),
            )
            .on_scroll(cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                let (dx, dy) = match ev.delta {
                    ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
                    ScrollDelta::Lines(l) => (l.x * 36., l.y * 36.),
                };
                let delta = if dx.abs() > dy.abs() { dx } else { dy };
                let b = this.interaction.bounds.get();
                if dy.abs() > dx.abs()
                    && f32::from(b.size.height) <= scale.rows.min_height() + 0.5
                    && !crate::interaction::timeline_scroll_zoom(ev)
                {
                    return;
                }
                let span = if crate::interaction::timeline_scroll_zoom(ev) {
                    scale.window.zoom(
                        scale.total,
                        (delta / 200.).exp().clamp(0.5, 2.),
                        scale.fraction(b, ev.position),
                    )
                } else {
                    scale
                        .window
                        .pan(scale.total, -delta / f32::from(b.size.width).max(1.))
                };
                this.time_view(scale, span, cx);
                cx.stop_propagation();
            }))
            .on_pinch(cx.listener(move |this, ev: &gpui::PinchEvent, _, cx| {
                let center = scale.fraction(this.interaction.bounds.get(), ev.position);
                this.time_view(
                    scale,
                    scale.window.zoom(scale.total, 1. + ev.delta, center),
                    cx,
                );
                cx.stop_propagation();
            }))
            .child(
                canvas(
                    move |b, window, _| {
                        if bounds.replace(b) != b {
                            window.request_animation_frame();
                        }
                    },
                    move |b, _, w, cx| plot.paint(b, &overlay, w, cx),
                )
                .size_full(),
            )
    }
}
