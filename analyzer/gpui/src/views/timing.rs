//! Timing keeps the source row stable while changing the comparison clock.
//! The selected ID follows the media, not its column on screen.
mod interleave;

use analyzer_app::{
    AppCommand, SessionState, TimelineAxisMode as Axis, TimingField, TimingMode, TimingWindow,
    format_micros, timing_window,
};
use analyzer_core::{EntityAnchor, FrameKind};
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
    stores::AppServices,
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
    fn cell(&self, index: usize, clock: Axis, lower: bool) -> gpui::base::Button {
        let p = &self.model.points[index];
        let current = index == self.model.selected;
        let id = p.id;
        let badge = self
            .tab
            .session
            .frame(id)
            .map_or("—", |f| analyzer_app::frame_badge(&self.tab.session, f));
        let ink = if p.damaged {
            colors::danger()
        } else if p.propagated {
            colors::warning()
        } else if badge == "AUD" {
            colors::audio()
        } else {
            colors::picture(badge)
        };
        let value = p.readout(clock);
        let title = format!("#{} {}", id.0, crate::components::compact_badge(badge));
        let label = format!(
            "{} · #{}  {badge} · {} {value}{}",
            if lower {
                t!("timing_sorted")
            } else {
                t!("timing_order")
            },
            id.0,
            clock.label(),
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
    fn graph(&self, short: bool) -> Div {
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
            .child(connectors(m, short))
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

fn connectors(m: &TimingWindow, short: bool) -> impl gpui::IntoElement + use<> {
    let count = m.points.len();
    let ordered = m.order.len();
    let selected = m.selected;
    let mut edges: Vec<_> = m
        .order
        .iter()
        .enumerate()
        .map(|(to, &from)| (from, to, m.points[from].damaged))
        .collect();
    edges.sort_by_key(|&(from, ..)| from == selected);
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
                let mut path = PathBuilder::stroke(px(if from == selected { 2.25 } else { 1.25 }));
                path.move_to(point(a, y0));
                path.cubic_bezier_to(point(b, y1), point(a, half), point(b, half));
                if let Ok(path) = path.build() {
                    let color = if from == selected {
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
    .h(px(if short { 47. } else { 79. }))
}

/// A configuration record can have a tag timestamp but is not evidence
/// of frame cadence. Keep its raw time without reporting a false rollback.
fn clock_readout(
    services: &AppServices,
    tab: &SessionState,
    model: &TimingWindow,
    wide: bool,
) -> Div {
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
            format_micros(pts.saturating_sub(dts)),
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
        .w_full()
        .flex_none()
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
    let mut shortcuts = div().flex().flex_wrap().items_center().gap_1();
    if let Some(prev) = model.previous.as_ref().filter(|_| media) {
        let frame = prev.id;
        shortcuts = shortcuts.child(
            tool("clock-previous")
                .icon(IconName::ArrowLeft)
                .label(t!("timing_prev_record", record = frame.0).into_owned())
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
    if p.dts.is_some() {
        let svc = services.clone();
        shortcuts = shortcuts.child(
            tool("clock-evidence")
                .icon(IconName::Clock)
                .label(t!("timing_dts", record = current.0).into_owned())
                .tooltip(t!("timing_flv"))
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
        .flex_col()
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

pub fn render(
    services: &AppServices,
    filter_open: bool,
    (width, height): (f32, f32),
    cx: &App,
) -> Div {
    let tab = services.engine.read(cx).active_tab();
    let svc = services.clone();
    let mut modes = vec![
        (t!("timing_track_order"), TimingMode::Track),
        (t!("guide_interleave"), TimingMode::Interleave),
    ];
    let can_map = tab.can_map_record();
    if can_map {
        modes.push((t!("timing_map"), TimingMode::ByteMap));
    }
    let active = if !can_map && tab.timing_mode == TimingMode::ByteMap {
        TimingMode::Track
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
    let model = timing_window(tab, timing_columns(width, false));
    let mut bar = toolbar("time-controls").child(mode.flex_none());
    let mut details = div()
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        .gap(metrics().gap)
        .px(metrics().padding)
        .py_2()
        .text_size(metrics().small);
    let grid = (active == TimingMode::Interleave)
        .then(|| tab.interleave_window(timing_columns(width, true)))
        .flatten();
    let map = tab.record_map();
    let mut layers = None;
    if let Some(grid) = grid.as_ref() {
        layers = Some(grid.layers);
        details = details
            .child(data::section(t!("timing_all")))
            .child(interleave::render(services, tab, grid))
            .child(
                div()
                    .text_color(colors::text_secondary())
                    .child(t!("timing_columns")),
            );
    } else if active == TimingMode::ByteMap
        && let Some(map) = map.as_ref()
    {
        layers = Some(map.layers);
        details = details
            .child(data::section(t!("timing_aligned")))
            .child(record_map::render(services, tab, map, width))
            .child(
                div()
                    .text_color(colors::text_secondary())
                    .child(t!("timing_map_help")),
            );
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
        details = details.child(
            Order {
                services,
                tab,
                model: lens,
            }
            .graph(height < 510.),
        );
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
        details = details.child(clock_readout(services, tab, lens, width >= 466.));
    }
    let mut body = div()
        .id("timing-tools")
        .flex_1()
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
}

#[cfg(test)]
mod tests {
    #[test]
    fn clock_rows_and_interleaved_records_fit_the_actual_pane() {
        assert_eq!(super::timing_columns(340., false), 3);
        assert_eq!(super::timing_columns(840., false), 9);
        assert_eq!(super::timing_columns(840., true), 7);
        assert_eq!(super::timing_columns(3200., true), 15);
    }
}
