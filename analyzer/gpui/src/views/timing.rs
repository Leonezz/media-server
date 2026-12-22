//! Timing keeps the source row stable while changing the comparison clock.
//! The selected ID follows the media, not its column on screen.
mod interleave;

use crate::components::slots::RowScroll;
use gpui::{ScrollDelta, ScrollEvent, ScrollStrategy, uniform_list};
use gpui_kit::component::scroll::Scrollbar;
use std::{cell::Cell, rc::Rc};

use analyzer_app::{
    AppCommand, InterleaveWindow, SessionState, TimelineAxisMode as Axis, TimingField, TimingMode,
    TimingWindow, format_micros, timing_window,
};
use analyzer_core::{EntityAnchor, FrameId, FrameKind};
use gpui::{
    App, Div, FontWeight, InteractiveElement as _, ParentElement as _, PathBuilder,
    StatefulInteractiveElement as _, Styled as _, assets::IconName, canvas, div, point,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{button::Button, tooltip::Tooltip};
use rust_i18n::t;

use crate::{
    components::{action, data, segmented, toggle, tool, toolbar_icon, workspace::toolbar},
    design::{colors, metrics},
    stores::{AppServices, ViewRevision},
    widgets::{layers, record_map},
};

fn track_controls(services: &AppServices, tab: &SessionState) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .children(tab.session.tracks.iter().map(|track| {
            let id = track.id;
            let showing = !tab.filter.hidden_tracks.contains(&id);
            let svc = services.clone();
            let label = t!(
                "timing_axis",
                axis = if showing {
                    t!("filter_bar_hide")
                } else {
                    t!("workbench_show")
                },
                suffix = track.label
            )
            .into_owned();
            toggle(tool(("time-track", id.0 as usize)), showing)
                .label(format!("T{}  {}", id.0, track.codec.short_name()))
                .tooltip(label.clone())
                .accessibility_label(label)
                .on_click(move |_, w, cx| {
                    svc.dispatch(AppCommand::ToggleTrackFilter(id), Some(w), cx)
                })
        }))
}

struct Order<'a> {
    services: &'a AppServices,
    tab: &'a SessionState,
    model: &'a TimingWindow,
}

impl Order<'_> {
    fn badge(tab: &SessionState, p: &analyzer_app::TimingPoint) -> (&'static str, gpui::Hsla) {
        let id = p.id;
        let badge = tab
            .session
            .frame(id)
            .map_or("—", |f| analyzer_app::frame_badge(&tab.session, f));
        let ink = if p.damaged {
            colors::danger()
        } else if p.propagated {
            colors::warning()
        } else if badge == "AUD" {
            colors::audio()
        } else {
            colors::picture(badge)
        };
        (badge, ink)
    }

    fn cell(&self, index: usize, clock: Axis, lower: bool) -> gpui::base::Button {
        let p = &self.model.points[index];
        let id = p.id;
        let current = Some(index) == self.model.selected;
        let (badge, ink) = Self::badge(self.tab, p);
        let value = p.readout(clock);
        let title = format!("#{} {}", id.0, crate::components::compact_badge(badge));
        let label = format!(
            "{} · #{}  {badge} · {} {}{}",
            if lower {
                t!("timing_sorted")
            } else {
                t!("timing_order")
            },
            id.0,
            clock.label(),
            value.trim_start_matches("POC "),
            if p.damaged {
                t!("timing_damaged")
            } else if p.propagated {
                t!("timing_affected")
            } else {
                "".into()
            }
        );
        let svc = self.services.clone();
        gpui::base::Button::new((
            if lower { "clock-entry" } else { "source-entry" },
            id.0 as usize,
        ))
        .tab_stop(true)
        .selected(current)
        .accessibility_label(label.clone())
        .tooltip(move |w, cx| Tooltip::new(label.clone()).build(w, cx))
        .flex_1()
        .min_w_0()
        .mx(px(2.))
        .py(px(6.))
        .px_1()
        .rounded(px(5.))
        .border_1()
        .border_color(if current {
            colors::accent()
        } else if p.damaged {
            ink
        } else {
            gpui::transparent_black()
        })
        .bg(if current {
            colors::selected()
        } else {
            colors::deck()
        })
        .cursor_pointer()
        .flex()
        .flex_col()
        .gap(px(3.))
        .text_center()
        .hover(|el| el.bg(colors::bg_elevated()))
        .text_size(metrics().small)
        .child(
            div()
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if current { colors::accent() } else { ink })
                .child(title),
        )
        .when(clock != Axis::Source, |el| {
            el.child(
                div().truncate().text_color(colors::text_secondary()).child(
                    value
                        .trim_end_matches(" ms")
                        .trim_start_matches("POC ")
                        .to_owned(),
                ),
            )
        })
        .on_click(move |_, w, cx| {
            svc.dispatch(
                AppCommand::SelectAnchor(EntityAnchor::Frame(id)),
                Some(w),
                cx,
            )
        })
    }
    fn records(
        services: &AppServices,
        tab: &SessionState,
        mode: TimingMode,
        viewport: &mut Viewport,
    ) -> impl gpui::IntoElement + use<> {
        let m = metrics();
        let rows = tab.timing_rows(mode);
        let len = rows.len();
        let selected = tab.inspected_frame();
        let handle = viewport.table.layout(
            m.row,
            selected.map(|id| rows.rank(id)).filter(|&at| at < len),
        );
        if let Some((rank, strategy)) = viewport.reveal.take() {
            handle.scroll_to_item(rank, strategy);
        }
        // Columns must not jump as the virtual list scrolls past a header,
        // audio record, or a packet without an arrival timestamp.
        let arrival = tab.session.has_packet_arrivals;
        let poc = tab
            .session
            .tracks
            .iter()
            .any(|t| t.kind == analyzer_core::TrackKind::Video);
        let cell = |value: String| {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_right()
                .child(value)
        };
        let clock = |v: Option<i64>| {
            v.map_or_else(
                || "—".to_owned(),
                |v| format_micros(v).trim_end_matches(" ms").to_owned(),
            )
        };
        let cells = move |record: String,
                          ink: gpui::Hsla,
                          p: Option<&analyzer_app::TimingPoint>,
                          size: Option<usize>,
                          largest: usize| {
            let mut row = div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .text_size(m.small)
                .child(
                    div()
                        .w(m.small * 10.5)
                        .truncate()
                        .text_color(ink)
                        .font_weight(FontWeight::MEDIUM)
                        .child(record),
                );
            for (visible, axis) in [
                (true, Axis::Decode),
                (true, Axis::Presentation),
                (arrival, Axis::Arrival),
            ] {
                if visible {
                    row = row.child(cell(p.map_or_else(
                        || format!("{} (ms)", axis.label()),
                        |p| clock(p.value(axis)),
                    )));
                }
            }
            {
                row = row.child(cell(p.map_or_else(
                    || "PTS − DTS (ms)".into(),
                    |p| clock(composition_offset(p.pts, p.dts)),
                )));
            }
            if poc {
                row = row.child(cell(p.map_or_else(
                    || "POC".into(),
                    |p| p.poc.map_or_else(|| "—".into(), |value| value.to_string()),
                )));
            }
            row.child(cell(p.map_or_else(
                || t!("interleave_packets").into_owned(),
                |p| p.packets.to_string(),
            )))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .text_right()
                    .when_some(size, |el, bytes| {
                        el.child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left_0()
                                .w(gpui::relative(bytes as f32 / largest as f32))
                                .rounded(px(2.))
                                .bg(ink.opacity(0.17)),
                        )
                    })
                    .child(div().truncate().child(size.map_or_else(
                        || t!("stage_record_size").into_owned(),
                        crate::components::bytes,
                    ))),
            )
        };
        let header = cells(
            t!("timing_table_record").into_owned(),
            colors::text_secondary(),
            None,
            None,
            1,
        );
        let services = services.clone();
        let revision = ViewRevision::new(tab);
        let list = uniform_list("timing-detail-list", len, move |range, _, cx| {
            let tab = services.engine.read(cx).active_tab();
            if ViewRevision::new(tab) != revision {
                return Vec::new();
            }
            let rows = tab.timing_rows(mode);
            let points = range
                .filter_map(|at| {
                    let id = rows.get(at)?;
                    Some((
                        analyzer_app::TimingPoint::new(&tab.session, id)?,
                        tab.session.frame_byte_len(id),
                    ))
                })
                .collect::<Vec<_>>();
            let largest = points
                .iter()
                .map(|(_, size)| *size)
                .max()
                .unwrap_or(1)
                .max(1);
            points
                .into_iter()
                .map(|(point, size)| {
                    let p = &point;
                    let (badge, ink) = Self::badge(tab, p);
                    let name = format!(
                        "T{} · #{}  {}",
                        p.track.0,
                        p.id.0,
                        crate::components::compact_badge(badge)
                    );
                    let selected = Some(p.id) == selected;
                    let id = p.id;
                    let svc = services.clone();
                    let mut summary = name.clone();
                    for clock in [
                        Axis::Decode,
                        Axis::Presentation,
                        Axis::Arrival,
                        Axis::PictureOrder,
                    ] {
                        if p.value(clock).is_some() {
                            summary.push_str(&format!(
                                "  ·  {} {}",
                                clock.label(),
                                p.readout(clock).trim_start_matches("POC ")
                            ));
                        }
                    }
                    summary.push_str(&format!("  ·  {size} B"));
                    gpui::base::Button::new(("timing-record", id.0 as usize))
                        .tab_stop(true)
                        .accessibility_label(summary)
                        .selected(selected)
                        .w_full()
                        .h(m.row)
                        .flex()
                        .items_center()
                        .border_b_1()
                        .border_color(colors::rule())
                        .cursor_pointer()
                        .when(selected, |el| {
                            el.bg(colors::selected())
                                .text_color(colors::accent())
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(!selected, |el| el.hover(|el| el.bg(colors::bg_surface())))
                        .child(cells(name, ink, Some(p), Some(size), largest))
                        .on_click(move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::SelectAnchor(EntityAnchor::Frame(id)),
                                Some(w),
                                cx,
                            )
                        })
                })
                .collect()
        })
        .track_scroll(handle)
        .h_full();
        let table = div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .min_w(m.small * (55. + 9. * (usize::from(arrival) + usize::from(poc)) as f32))
            .child(
                header
                    .flex_none()
                    .h(m.row)
                    .bg(colors::bg_surface())
                    .text_color(colors::text_secondary()),
            )
            .child(div().flex_1().min_h_0().w_full().child(list));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .w_full()
            .px(m.padding)
            .py_1()
            .border_t_1()
            .border_color(colors::border())
            .child(
                data::section(if mode == TimingMode::Track {
                    t!("timing_nearby_records")
                } else {
                    t!("timing_visible_records", count = len)
                })
                .flex_none()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(m.small)
                        .font_weight(FontWeight::NORMAL)
                        .text_color(colors::text_secondary())
                        .child(t!("timing_window_scale")),
                ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pr(Scrollbar::width())
                    .child(
                        div()
                            .id("track-records")
                            .size_full()
                            .overflow_x_scroll()
                            .child(table),
                    )
                    .child(RowScroll::scrollbar("timing-detail-scroll", handle).top(m.row)),
            )
    }

    fn graph(&self, height: f32) -> Div {
        let m = self.model;
        let p = m.selected();
        let top = if p.dts.is_some() {
            Axis::Decode
        } else if p.pts.is_some() {
            Axis::Presentation
        } else if p.poc.is_some() {
            Axis::PictureOrder
        } else {
            Axis::Source
        };
        let label = |name: String| {
            div()
                .text_size(metrics().font)
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(name)
        };
        let source = match top {
            Axis::Source => t!("timing_order").into_owned(),
            Axis::PictureOrder => t!("timing_poc").into_owned(),
            t => t!("timing_clock", clock = t.label()).into_owned(),
        };
        let top_row = div()
            .flex_none()
            .w_full()
            .flex()
            .children((0..m.points.len()).map(|i| self.cell(i, top, false)));
        let graph = div()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .child(
                data::section(source).child(
                    div()
                        .truncate()
                        .text_color(colors::text_muted())
                        .text_size(metrics().small)
                        .font_weight(FontWeight::NORMAL)
                        .child(
                            t!(
                                "timing_neighbors",
                                track = p.track.0,
                                count = m.points.len()
                            )
                            .into_owned(),
                        ),
                ),
            )
            .child(top_row);
        let dest = match m.clock {
            Axis::Presentation => t!("timing_presentation"),
            Axis::Decode => t!("timing_decode"),
            Axis::Arrival => t!("timing_receive"),
            Axis::PictureOrder => t!("timing_poc_order"),
            Axis::Source => return graph,
        };
        graph
            .child(connectors(m, height))
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .flex()
                    .children(m.order.iter().map(|&i| self.cell(i, m.clock, true))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .min_h(metrics().row)
                    .gap_3()
                    .child(label(dest.into_owned()))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(colors::text_muted())
                            .child(if m.order.len() < m.points.len() {
                                t!("timing_no_clock")
                            } else {
                                t!("timing_link")
                            }),
                    ),
            )
    }
}

fn composition_offset(pts: Option<i64>, dts: Option<i64>) -> Option<i64> {
    pts?.checked_sub(dts?)
}

fn connectors(m: &TimingWindow, height: f32) -> impl gpui::IntoElement + use<> {
    let count = m.points.len();
    let ordered = m.order.len();
    let selected = m.selected;
    let mut edges: Vec<_> = m
        .order
        .iter()
        .enumerate()
        .map(|(to, &from)| (from, to, m.points[from].damaged))
        .collect();
    edges.sort_by_key(|&(from, ..)| Some(from) == selected);
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let y0 = bounds.origin.y;
            let y1 = y0 + bounds.size.height;
            let half = y0 + bounds.size.height * 0.52;
            for &(from, to, damaged) in &edges {
                let x = |index: usize, n: usize| {
                    bounds.origin.x + bounds.size.width * ((index as f32 + 0.5) / n.max(1) as f32)
                };
                let (a, b) = (x(from, count), x(to, ordered));
                let mut path =
                    PathBuilder::stroke(px(if Some(from) == selected { 2.25 } else { 1.25 }));
                path.move_to(point(a, y0));
                path.cubic_bezier_to(point(b, y1), point(a, half), point(b, half));
                if let Ok(path) = path.build() {
                    let color = if Some(from) == selected {
                        colors::accent()
                    } else if damaged {
                        colors::danger()
                    } else if from != to && count == ordered {
                        colors::field()
                    } else {
                        colors::border_bright()
                    };
                    window.paint_path(path, color);
                }
            }
        },
    )
    .w_full()
    .h(px(
        (height * 0.14 - 19.).clamp(45., 148.) * crate::design::current().text_size.factor()
    ))
}

/// A configuration record can have a tag timestamp but is not evidence
/// of frame cadence. Keep its raw time without reporting a false rollback.
fn clock_readout(
    services: &AppServices,
    tab: &SessionState,
    model: &TimingWindow,
    width: f32,
) -> Div {
    let wide = width >= 410.;
    let inline = width >= 670.;
    let p = model.selected();
    let media = tab.session.frame(p.id).is_some_and(|f| {
        matches!(
            f.kind,
            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
        )
    });
    let axis = if p.dts.is_some() {
        Axis::Decode
    } else if p.pts.is_some() {
        Axis::Presentation
    } else if p.arrival.is_some() {
        Axis::Arrival
    } else {
        Axis::Source
    };
    let delta = model.delta(axis).filter(|_| media && axis != Axis::Source);
    let rollback = axis == Axis::Decode && delta.is_some_and(|t| t < 0);
    let comparison = match (&model.previous, delta) {
        (Some(prev), Some(_)) => format!(
            "#{}  {}   →   #{}  {}",
            prev.id.0,
            prev.readout(axis),
            p.id.0,
            p.readout(axis)
        ),
        _ if axis == Axis::Source => t!("timing_no_timestamp").into_owned(),
        _ if !media => t!("timing_config").into_owned(),
        _ => t!("timing_no_previous").into_owned(),
    };
    let first = if axis == Axis::Source {
        t!("timing_file_index").into_owned()
    } else if rollback {
        t!("timing_regression").into_owned()
    } else {
        t!("timing_delta", delta = axis.label()).into_owned()
    };
    let value = if axis == Axis::Source {
        p.readout(axis)
    } else {
        delta.map_or_else(|| "—".into(), format_micros)
    };
    let second = if let (Some(pts), Some(dts)) = (p.pts, p.dts) {
        data::measurement(
            t!("timing_pts_delta"),
            composition_offset(p.pts, p.dts).map_or_else(|| "—".into(), format_micros),
            format!("PTS {} · DTS {}", format_micros(pts), format_micros(dts)),
            colors::text_primary(),
        )
    } else if let Some(arrival) = p.arrival {
        data::measurement(
            t!("timing_first_packet"),
            format_micros(arrival),
            t!("timing_packets", count = p.packets).into_owned(),
            colors::text_primary(),
        )
    } else if let Some(poc) = p.poc {
        data::measurement(
            t!("timing_picture_order"),
            format!("POC {poc}"),
            format!("GOP {}", p.gop),
            colors::text_primary(),
        )
    } else {
        data::measurement(
            t!("locate_presentation"),
            p.readout(Axis::Presentation),
            t!("timing_track_record", track = p.track.0, record = p.id.0).into_owned(),
            colors::text_primary(),
        )
    };
    let svc = services.clone();
    let pair = div()
        .flex()
        .min_w_0()
        .when(inline, |el| el.flex_1())
        .when(!inline, |el| el.w_full().flex_none())
        .gap(metrics().gap)
        .when(!wide, |el| el.flex_col())
        .child(
            data::measurement(
                first,
                value,
                comparison,
                if rollback {
                    colors::danger()
                } else {
                    colors::text_primary()
                },
            )
            .when(!wide, |el| el.flex_none().w_full()),
        )
        .child(second.when(!wide, |el| el.flex_none().w_full()));
    let current = p.id;
    let mut shortcuts = div()
        .id("clock-shortcuts")
        .overflow_x_scroll()
        .when(!inline, |el| el.w_full())
        .h(metrics().control)
        .flex_none()
        .flex()
        .items_center()
        .gap_1()
        .whitespace_nowrap();
    if let Some(prev) = model.previous.as_ref().filter(|_| media) {
        let frame = prev.id;
        shortcuts = shortcuts.child(
            tool("clock-previous")
                .icon(IconName::ArrowLeft)
                .accessibility_label(t!("timing_prev_record", record = frame.0).into_owned())
                .when(!inline || width >= 1020., |el| {
                    el.label(t!("timing_prev_record", record = frame.0).into_owned())
                })
                .tooltip(t!("timing_prev_hint"))
                .on_click(move |_, w, cx| {
                    let cmd = if axis == Axis::Decode {
                        AppCommand::SelectTimingField {
                            frame,
                            field: TimingField::Decode,
                        }
                    } else {
                        AppCommand::SelectAnchor(EntityAnchor::Frame(frame))
                    };
                    svc.dispatch(cmd, Some(w), cx);
                }),
        );
    }
    if p.dts.is_some() && !tab.session.format.profile.decode_fields.is_empty() {
        let svc = services.clone();
        shortcuts = shortcuts.child(
            tool("clock-evidence")
                .icon(IconName::Clock)
                .accessibility_label(t!("timing_dts", record = current.0).into_owned())
                .when(!inline || width >= 1020., |el| {
                    el.label(t!("timing_dts", record = current.0).into_owned())
                })
                .tooltip(t!("timing_decode_field_hint"))
                .on_click(move |_, w, cx| {
                    svc.dispatch(
                        AppCommand::SelectTimingField {
                            frame: current,
                            field: TimingField::Decode,
                        },
                        Some(w),
                        cx,
                    )
                }),
        );
    }
    if !tab.frame_visible(p.id) {
        let svc = services.clone();
        shortcuts = shortcuts.child(
            action("reveal-timing-record")
                .outline()
                .label(t!("timing_hidden"))
                .on_click(move |_, w, cx| svc.dispatch(AppCommand::ClearFilter, Some(w), cx)),
        );
    }
    div()
        .flex()
        .when(!inline, |el| el.flex_col())
        .w_full()
        .flex_none()
        .gap_1()
        .child(pair)
        .child(shortcuts)
}

fn inspect(services: &AppServices, tab: &SessionState, width: f32) -> Button {
    let svc = services.clone();
    let anchor = tab.selection.anchor;
    toolbar_icon(
        action("inspect-timing-field").outline(),
        IconName::Binary,
        t!("overview_bitstream"),
        width <= 680.,
    )
    .accessibility_label(t!("timing_expand"))
    .tooltip(t!("timing_inspect"))
    .on_click(move |_, w, cx| {
        svc.dispatch(
            AppCommand::OpenInView {
                view: analyzer_app::AnalysisView::Bitstream,
                anchor,
            },
            Some(w),
            cx,
        )
    })
}

fn clock_picker(services: &AppServices, model: &TimingWindow) -> Div {
    let options: Vec<_> = model
        .available
        .iter()
        .map(|&axis| (axis.label(), axis))
        .collect();
    let svc = services.clone();
    segmented(
        "time-axis",
        t!("timing_sort"),
        model.clock,
        &options,
        move |axis, w, cx| svc.dispatch(AppCommand::SetTimelineAxis(axis), Some(w), cx),
    )
}

fn timing_columns(width: f32, interleave: bool) -> usize {
    let (label, slot) = if interleave { (98., 95.) } else { (28., 88.) };
    ((width - label) / slot).clamp(3., 15.) as usize
}

/// Horizontal browsing changes the visible ranks only. Selection, clock
/// comparisons and the vertical list keep independent positions.
#[derive(Default)]
pub(crate) struct Viewport {
    owner: Option<(ViewRevision, TimingMode, Option<analyzer_core::TrackId>)>,
    selected: Option<FrameId>,
    start: usize,
    remainder: f32,
    count: usize,
    max: usize,
    generation: usize,
    pending: Rc<Cell<Option<f32>>>,
    table: RowScroll,
    reveal: Option<(usize, ScrollStrategy)>,
}

impl Viewport {
    fn project(
        &mut self,
        tab: &SessionState,
        active: TimingMode,
        width: f32,
    ) -> (Option<TimingWindow>, Option<InterleaveWindow>) {
        let revision = ViewRevision::new(tab);
        let selected = tab.inspected_frame();
        let track = selected
            .and_then(|id| tab.session.frame(id))
            .filter(|_| active == TimingMode::Track)
            .map(|f| f.track_id);
        let reset = !self.owner.is_some_and(|(old, mode, t)| {
            mode == active && t == track && (old == revision || old.can_append_to(tab))
        });
        let rows = tab.timing_rows(active);
        self.count = timing_columns(width, active == TimingMode::Interleave);
        self.max = rows.len().saturating_sub(self.count);
        if reset {
            self.table = RowScroll::default();
            self.pending = Rc::default();
            self.generation = self.generation.wrapping_add(1);
            self.start = 0;
            self.remainder = 0.;
            self.reveal = None;
        }
        if let Some(fraction) = self.pending.take() {
            let exact = fraction * self.max as f32;
            self.start = exact.round() as usize;
            self.remainder = exact - self.start as f32;
        }
        if (reset || selected != self.selected)
            && let Some(id) = selected
            && !rows.is_empty()
        {
            let rank = rows.rank(id).min(rows.len() - 1);
            if reset || rank < self.start || rank >= self.start + self.count {
                self.start = rank.saturating_sub(self.count / 2);
                self.remainder = 0.;
            }
            self.reveal = Some((
                rank,
                if reset {
                    ScrollStrategy::Center
                } else {
                    ScrollStrategy::Nearest
                },
            ));
        }
        self.start = self.start.min(self.max);
        self.owner = Some((revision, active, track));
        self.selected = selected;
        let model = timing_window(
            tab,
            self.count,
            (active == TimingMode::Track).then_some(self.start),
        );
        let grid = (active == TimingMode::Interleave)
            .then(|| tab.interleave_window(self.count, Some(self.start)))
            .flatten();
        (model, grid)
    }

    fn columns(
        &self,
        width: f32,
        content: impl gpui::IntoElement + 'static,
    ) -> gpui::Stateful<Div> {
        let pending = self.pending.clone();
        let pos = ((self.start as f32 + self.remainder) / self.max.max(1) as f32).clamp(0., 1.);
        let travel = (width / self.count as f32 * self.max as f32).max(1.);
        let can_scroll = self.max != 0;
        div()
            .id("timing-columns")
            .w_full()
            .flex_none()
            .child(content)
            .when(can_scroll, |el| {
                el.child(crate::widgets::timeline::horizontal_scroll(
                    "timing-pan",
                    self.generation,
                    self.pending.clone(),
                    width,
                    width + travel,
                    pos,
                ))
            })
            .on_scroll(move |ev: &ScrollEvent, w, cx| {
                if !can_scroll {
                    return;
                }
                let (x, y) = match ev.delta {
                    ScrollDelta::Pixels(d) => (f32::from(d.x), f32::from(d.y)),
                    ScrollDelta::Lines(d) => (d.x * 50., d.y * 50.),
                };
                // Vertical gestures can still reach the rest of a short pane.
                if x.abs() < y.abs() && !ev.modifiers.shift {
                    return;
                }
                let delta = if x.abs() >= y.abs() { x } else { y };
                // Preserve sub-column movement between high precision events.
                let next = (pending.get().unwrap_or(pos) - delta / travel).clamp(0., 1.);
                pending.set(Some(next));
                w.refresh();
                cx.stop_propagation();
            })
    }
}

pub fn render(
    services: &AppServices,
    viewport: &mut Viewport,
    filter_open: bool,
    (width, height): (f32, f32),
    cx: &App,
) -> Div {
    let tab = services.engine.read(cx).active_tab();
    let svc = services.clone();
    let mut modes = vec![
        (t!("guide_interleave"), TimingMode::Interleave),
        (t!("timing_track_order"), TimingMode::Track),
    ];
    let can_map = tab.can_map_record();
    if can_map {
        modes.push((t!("timing_map"), TimingMode::ByteMap));
    }
    let active = if !can_map && tab.timing_mode == TimingMode::ByteMap {
        TimingMode::Interleave
    } else {
        tab.timing_mode
    };
    let mode = segmented(
        "timing-mode",
        t!("timing_title"),
        active,
        &modes,
        move |mode, w, cx| svc.dispatch(AppCommand::SetTimingMode(mode), Some(w), cx),
    );
    let (model, grid) = viewport.project(tab, active, width);
    let mut bar = toolbar("time-controls").child(mode.flex_none());
    let heading = |title, help: std::borrow::Cow<'static, str>| {
        let hint = gpui::SharedString::from(help.clone());
        data::section(title).child(
            crate::components::readout("timing-help", help.clone())
                .tooltip(move |w, cx| Tooltip::new(hint.clone()).build(w, cx))
                .min_w_0()
                .truncate()
                .text_size(metrics().small)
                .font_weight(FontWeight::NORMAL)
                .text_color(colors::text_secondary())
                .child(help),
        )
    };
    let mut details = div()
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .px(metrics().padding)
        .py_1()
        .text_size(metrics().small);
    let map = if active == TimingMode::ByteMap {
        tab.detailed_record_map()
    } else {
        tab.record_map()
    };
    let mut layers = None;
    if let Some(grid) = grid.as_ref() {
        layers = Some(grid.layers);
        details = details
            .child(heading(t!("timing_all"), t!("timing_columns")))
            .child(viewport.columns(width, interleave::render(services, tab, grid)));
    } else if active == TimingMode::Interleave {
        details = details.child(div().p_3().child(t!("timing_empty")));
    } else if active == TimingMode::ByteMap
        && let Some(map) = map.as_ref()
    {
        layers = Some(map.layers);
        details = details
            .child(heading(t!("timing_aligned"), t!("timing_map_help")))
            .child(record_map::render(services, tab, map, width));
    } else if let Some(lens) = model.as_ref() {
        if lens.available.len() > 1 {
            let picker = clock_picker(services, lens).flex_none();
            if width >= 566. {
                bar = bar.child(picker);
            } else {
                details = details.child(picker.self_start());
            }
        }
        if !filter_open && width >= 950. {
            bar = bar.child(track_controls(services, tab).flex_none());
        }
        if lens.points.is_empty() {
            details = details.child(div().p_3().child(t!("timing_empty")));
        } else {
            details = details.child(
                viewport.columns(
                    width,
                    Order {
                        services,
                        tab,
                        model: lens,
                    }
                    .graph(height),
                ),
            );
        }
    } else {
        details = details.child(data::empty(
            IconName::Clock,
            t!("timing_unlinked"),
            t!("timing_select"),
        ));
    }
    if let Some(available) = layers {
        let switches = layers::controls(services, tab.syntax_scope, available);
        if width > 610. {
            bar = bar.child(switches);
        } else {
            details = div().px_2().child(switches).child(details);
        }
    }
    bar = bar
        .child(div().flex_1())
        .when(tab.inspect_view.is_some(), |el| {
            el.child(inspect(services, tab, width))
        });
    if let Some(lens) = model.as_ref() {
        details = details.child(clock_readout(services, tab, lens, width));
    }
    // Keep both axes reachable on a short display. An overflowing diagram
    // scrolls within its own region, never pushing the record list offscreen.
    let has_records = !tab.timing_rows(active).is_empty();
    let mut body = div()
        .id("timing-tools")
        .flex()
        .flex_col()
        .when(has_records, |el| el.flex_none().max_h(gpui::relative(0.61)))
        .when(!has_records, |el| el.flex_1())
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .child(details);
    if active != TimingMode::ByteMap
        && let Some(map) = map.as_ref()
    {
        body = body.child(
            div()
                .w_full()
                .flex_none()
                .border_t_1()
                .border_color(colors::border())
                .px(metrics().padding)
                .py_1()
                .when(active == TimingMode::Track, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(metrics().font)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(t!("timing_selection")),
                            )
                            .child(layers::controls(services, tab.syntax_scope, map.layers)),
                    )
                })
                .child(record_map::render(services, tab, map, width)),
        );
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(colors::bg_panel())
        .child(bar)
        .child(body)
        .when(has_records, |el| {
            el.child(Order::records(services, tab, active, viewport))
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn repeated_click_keeps_the_row_but_another_source_starts_centered() {
        use super::{EntityAnchor, FrameId, SessionState, TimingMode, Viewport};
        use analyzer_app::SessionId;
        use analyzer_inputs::demo;

        let source = || {
            let session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
            SessionState::new(SessionId(7), "demo".into(), None, false, session).0
        };
        let mut viewport = Viewport::default();
        let mut select = |tab: &mut SessionState, id| {
            tab.select_anchor(EntityAnchor::Frame(FrameId(id)), true);
            viewport
                .project(tab, TimingMode::Interleave, 600.)
                .1
                .unwrap()
                .selected
                .unwrap()
        };
        let mut tab = source();
        assert_eq!(select(&mut tab, 5), 2);
        assert_eq!(select(&mut tab, 7), 4);
        assert_eq!(select(&mut tab, 7), 4);
        assert_eq!(select(&mut source(), 7), 2);
    }

    #[test]
    fn scrolling_does_not_select_and_track_filter_resets_both_viewports() {
        use super::{EntityAnchor, FrameId, SessionState, TimingMode, Viewport};
        let session =
            analyzer_inputs::demo::http_flv_demo(analyzer_inputs::demo::build_demo_flv_bytes())
                .unwrap();
        let (mut tab, _) = SessionState::new(
            analyzer_app::SessionId(1),
            "demo".into(),
            None,
            false,
            session,
        );
        let mut viewport = Viewport::default();
        tab.select_anchor(EntityAnchor::Frame(FrameId(5)), true);
        let before = tab.current_position();
        let mode = TimingMode::default();
        let grid = viewport.project(&tab, mode, 600.).1.unwrap();
        assert!(
            grid.records
                .iter()
                .any(|r| r.point.track != grid.records[0].point.track)
        );
        let pending = viewport.pending.clone();
        pending.set(Some(1.));
        let end = viewport.project(&tab, mode, 600.).1.unwrap();
        assert_eq!(
            end.records.last().unwrap().point.id,
            tab.filter.visible_frame_ids.last().unwrap().0
        );
        assert!(end.selected.is_none());
        assert_eq!(before, tab.current_position());
        let hidden = tab.session.frame(FrameId(5)).unwrap().track_id;
        tab.toggle_track_filter(hidden);
        pending.set(Some(1.));
        let filtered = viewport.project(&tab, mode, 600.).1.unwrap();
        assert!(filtered.records.iter().all(|r| r.point.track != hidden));
        assert_ne!(viewport.start, viewport.max);
        assert_eq!(filtered.selected, None);
    }

    #[test]
    fn offsets_preserve_negative_and_unknown_times() {
        use super::composition_offset;
        assert_eq!(composition_offset(Some(-12), Some(8)), Some(-20));
        assert_eq!(composition_offset(Some(0), Some(0)), Some(0));
        assert_eq!(composition_offset(Some(0), None), None);
        assert_eq!(composition_offset(Some(i64::MAX), Some(-1)), None);
    }

    #[test]
    fn clock_rows_and_interleaved_records_fit_the_actual_pane() {
        assert_eq!(super::timing_columns(340., false), 3);
        assert_eq!(super::timing_columns(840., false), 9);
        assert_eq!(super::timing_columns(840., true), 7);
        assert_eq!(super::timing_columns(3200., true), 15);
    }
}
