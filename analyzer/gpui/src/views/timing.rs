//! The filmstrip is the global navigation surface. This bounded lens compares
//! file order with a measured clock on the current track. No pixel coordinates
//! or GPUI state enter the session model.
mod interleave;

use analyzer_app::{
    AppCommand, SessionState, TimelineAxisMode as Axis, TimingMode, TimingPoint, TimingWindow,
    format_micros, timing_window,
};
use analyzer_core::EntityAnchor;
use gpui::{
    App, Div, FontWeight, InteractiveElement as _, ParentElement as _, PathBuilder,
    StatefulInteractiveElement as _, Styled as _, Window, canvas, div, point,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{components::segmented, design::colors, stores::AppServices};

fn track_controls(services: &AppServices, tab: &SessionState) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .children(tab.session.tracks.iter().map(|track| {
            let id = track.id;
            let showing = !tab.filter.hidden_tracks.contains(&id);
            let svc = services.clone();
            Button::new(("time-track", id.0 as usize))
                .xsmall()
                .ghost()
                .label(format!("T{}  {}", id.0, track.codec.short_name()))
                .tooltip(format!(
                    "{} {} in the list and filmstrip",
                    if showing { "Hide" } else { "Show" },
                    track.label
                ))
                .accessibility_label(format!(
                    "{} track {} · {}",
                    track.label,
                    id.0,
                    if showing { "visible" } else { "hidden" }
                ))
                .selected(showing)
                .toggled(showing)
                .on_click(move |_, w, cx| {
                    svc.dispatch(AppCommand::ToggleTrackFilter(id), Some(w), cx)
                })
        }))
}

fn order_cell(
    services: &AppServices,
    p: &TimingPoint,
    clock: Axis,
    current: bool,
    lower: bool,
) -> gpui::base::Button {
    let frame = p.id;
    let id = frame.0 as usize;
    let svc = services.clone();
    let ink = if p.damaged {
        colors::danger()
    } else if p.propagated {
        colors::warning()
    } else if p.key {
        colors::keyframe()
    } else {
        colors::text_secondary()
    };
    let readout = p.readout(clock);
    let text = if lower && clock != Axis::Source {
        format!("#{id}  {}", readout.trim_end_matches(" ms"))
    } else {
        format!("#{id}")
    };
    let label = if lower {
        format!("Frame #{id} · {} {readout}", clock.label())
    } else {
        format!("Source order · frame #{id}")
    };
    gpui::base::Button::new((if lower { "clock-entry" } else { "source-entry" }, id))
        .tab_stop(true)
        .accessibility_label(label)
        .flex_1()
        .min_w_0()
        .mx(px(2.))
        .h(crate::design::metrics().row.min(px(33.)))
        .rounded(px(4.))
        .border_1()
        .border_color(if current {
            colors::accent()
        } else if p.damaged {
            ink
        } else {
            colors::border()
        })
        .bg(if current {
            colors::selected()
        } else {
            colors::bg_surface()
        })
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .hover(|el| el.bg(colors::bg_elevated()))
        .text_size(crate::design::metrics().small)
        .font_weight(if current {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if current { colors::accent() } else { ink })
        .child(div().min_w_0().truncate().child(text))
        .on_click(move |_, w, cx| {
            svc.dispatch(
                AppCommand::SelectAnchor(EntityAnchor::Frame(frame)),
                Some(w),
                cx,
            )
        })
}

fn order_graph(services: &AppServices, m: &TimingWindow) -> Div {
    let clock = m.clock;
    let count = m.points.len();
    let ordered = m.order.len();
    let selected = m.selected;
    let edges: Vec<_> = m
        .order
        .iter()
        .enumerate()
        .map(|(to, &from)| (from, to, m.points[from].damaged))
        .collect();
    let name = |label: String| {
        div()
            .w(px(88.))
            .flex_none()
            .text_xs()
            .text_color(colors::text_muted())
            .child(label)
    };
    let order_label = match clock {
        Axis::Source => "Index".to_string(),
        Axis::PictureOrder => "POC".to_string(),
        _ => format!("{} (ms)", clock.label()),
    };
    let connectors = canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            for &(from, to, damaged) in &edges {
                let x = |index: usize, n: usize| {
                    bounds.origin.x + bounds.size.width * ((index as f32 + 0.5) / n.max(1) as f32)
                };
                let a = x(from, count);
                let b = x(to, ordered);
                let mut path = PathBuilder::stroke(px(if from == selected { 2.0 } else { 1.0 }));
                path.move_to(point(a, bounds.origin.y));
                path.line_to(point(b, bounds.origin.y + bounds.size.height));
                if let Ok(path) = path.build() {
                    let color = if from == selected {
                        colors::accent()
                    } else if damaged {
                        colors::danger()
                    } else if from != to && count == ordered {
                        colors::warning()
                    } else {
                        colors::border_bright()
                    };
                    window.paint_path(path, color);
                }
            }
        },
    )
    .w_full()
    .h(px(21.));
    div()
        .flex()
        .flex_col()
        .w_full()
        .py_1()
        .child(
            div()
                .flex()
                .items_center()
                .child(name("Source".into()))
                .children(
                    m.points
                        .iter()
                        .enumerate()
                        .map(|(i, p)| order_cell(services, p, clock, i == selected, false)),
                ),
        )
        .child(div().pl(px(88.)).child(connectors))
        .child(
            div()
                .flex()
                .items_center()
                .child(name(order_label))
                .children(
                    m.order
                        .iter()
                        .map(|&i| order_cell(services, &m.points[i], clock, i == selected, true)),
                ),
        )
}

fn clock_readout(tab: &SessionState, model: &TimingWindow) -> impl gpui::IntoElement + use<> {
    let p = model.selected();
    let delta = model.delta(Axis::Decode);
    let metric = |name: &'static str, text: String, warning: bool| {
        crate::components::readout(name, format!("{name} · {text}"))
            .flex_none()
            .flex()
            .gap_1()
            .child(div().text_color(colors::text_muted()).child(name))
            .child(
                div()
                    .text_color(if warning {
                        colors::danger()
                    } else {
                        colors::text_primary()
                    })
                    .child(text),
            )
    };
    let rollback = delta.is_some_and(|v| v < 0);
    let compare = match (model.previous.as_ref(), p.dts, delta) {
        (Some(prev), Some(dts), Some(diff)) => Some(format!(
            "#{} {} → #{} {}  ({})",
            prev.id.0,
            prev.readout(Axis::Decode),
            p.id.0,
            format_micros(dts),
            format_micros(diff)
        )),
        _ => None,
    };
    let cts = p.pts.zip(p.dts).map(|(pts, dts)| pts.saturating_sub(dts));
    div()
        .id("timing-readout")
        .min_w_0()
        .flex_1()
        .overflow_x_scroll()
        .flex()
        .items_center()
        .gap_4()
        .text_xs()
        .whitespace_nowrap()
        .pb_1()
        .when_some(compare, |el, text| {
            el.child(metric(
                if rollback { "DTS rollback" } else { "Δ DTS" },
                text,
                rollback,
            ))
        })
        .when(p.pts.is_some(), |el| {
            el.child(metric("PTS", p.readout(Axis::Presentation), false))
        })
        .when_some(cts, |el, v| {
            el.child(metric("CTS", format_micros(v), false))
        })
        .when(p.arrival.is_some(), |el| {
            el.child(metric("First arrival", p.readout(Axis::Arrival), false))
        })
        .when_some(p.poc, |el, n| el.child(metric("POC", n.to_string(), false)))
        .when(p.pts.is_none(), |el| {
            el.child(metric("Media clock", "No timestamps".into(), false))
        })
        .child(metric("Packets", p.packets.to_string(), false))
        .when(!tab.frame_visible(p.id), |el| {
            el.child(metric("Selection", "Hidden by filters".into(), true))
        })
}

fn inspect(services: &AppServices, tab: &SessionState, width: f32) -> Button {
    let label = tab
        .inspect_view
        .as_ref()
        .and_then(|v| v.tree.get(tab.selection.selected_node_id?))
        .filter(|n| n.parent.is_some())
        .map(|n| n.name());
    let svc = services.clone();
    let anchor = tab.selection.anchor;
    Button::new("inspect-timing-field")
        .xsmall()
        .outline()
        .icon(gpui::assets::IconName::Binary)
        .label(if width < 795. {
            "Inspect".to_owned()
        } else {
            label.map_or("Inspect bytes".to_owned(), |name| format!("Inspect {name}"))
        })
        .accessibility_label(
            label.map_or("Inspect bytes".to_owned(), |name| format!("Inspect {name}")),
        )
        .tooltip("Open this selection in Bitstream with its syntax and bytes")
        .on_click(move |_, w, cx| {
            svc.dispatch(
                AppCommand::OpenInView {
                    view: analyzer_app::AnalysisView::Bitstream,
                    anchor,
                },
                Some(w),
                cx,
            );
        })
}

/// Switch between track clocks, interleaved records and the byte map
/// without changing the selected field. The list stays virtual.
pub fn render(services: &AppServices, filter_open: bool, window: &Window, cx: &App) -> Div {
    let tab = services.engine.read(cx).active_tab();
    let width =
        f32::from(window.viewport_size().width) / crate::design::current().text_size.factor();
    let count = ((width - 126.) / 102.).clamp(3., 15.) as usize;
    let model = timing_window(tab, count);
    let mut shell = div()
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        .bg(colors::bg_panel())
        .border_b_1()
        .border_color(colors::border())
        .px_3()
        .py_1()
        .text_xs();
    let svc = services.clone();
    let mut modes = vec![
        ("Track order", TimingMode::Track),
        ("Interleave", TimingMode::Interleave),
    ];
    let can_map = tab.can_map_record();
    if can_map {
        modes.push(("Byte map", TimingMode::ByteMap));
    }
    let active = if !can_map && tab.timing_mode == TimingMode::ByteMap {
        TimingMode::Track
    } else {
        tab.timing_mode
    };
    let mode = segmented(
        "timing-mode",
        "Timing layout",
        active,
        &modes,
        move |mode, w, cx| svc.dispatch(AppCommand::SetTimingMode(mode), Some(w), cx),
    );
    let mut bar = div()
        .id("time-controls")
        .w_full()
        .overflow_x_scroll()
        .min_h(crate::design::metrics().row + px(6.))
        .flex()
        .items_center()
        .gap_2()
        .whitespace_nowrap()
        .child(mode.flex_none());
    let current = tab.inspected_frame();
    if active == TimingMode::ByteMap
        && let Some(map) = tab.record_map()
    {
        bar = bar
            .child(crate::widgets::layers::LayerPicker::Interleave.render(
                services,
                tab.syntax_scope,
                map.layers,
            ))
            .child(div().flex_1())
            .child(inspect(services, tab, width));
        shell = shell
            .child(bar)
            .child(crate::widgets::record_map::render(services, tab, &map));
    } else if active == TimingMode::Interleave
        && let Some(grid) = tab.interleave_window(count)
    {
        bar = bar
            .child(crate::widgets::layers::LayerPicker::Interleave.render(
                services,
                tab.syntax_scope,
                grid.layers,
            ))
            .child(div().flex_1())
            .child(inspect(services, tab, width));
        shell = shell
            .child(bar)
            .child(interleave::render(services, tab, &grid));
    } else if let Some(lens) = &model {
        let options: Vec<_> = lens.available.iter().map(|&a| (a.label(), a)).collect();
        let svc = services.clone();
        let picker = segmented(
            "time-axis",
            "Compare source order with",
            lens.clock,
            &options,
            move |axis, w, cx| svc.dispatch(AppCommand::SetTimelineAxis(axis), Some(w), cx),
        );
        bar = bar
            .child(picker.flex_none())
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!(
                        "Track {}  ·  #{}",
                        lens.selected().track.0,
                        lens.selected().id.0
                    )),
            )
            .child(div().flex_1())
            .when(!filter_open && width >= 970., |el| {
                el.child(track_controls(services, tab).flex_none())
            })
            .child(inspect(services, tab, width));
        shell = shell.child(bar);
        if window.viewport_size().height >= px(590.) && lens.clock != Axis::Source {
            shell = shell.child(order_graph(services, lens));
        }
    } else {
        return shell.child(
            bar.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(colors::text_secondary())
                    .child("Select a frame or a mapped packet to compare clocks."),
            )
            .when(tab.inspect_view.is_some(), |el| {
                el.child(inspect(services, tab, width))
            }),
        );
    }
    let svc = services.clone();
    shell.child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .when(current.is_some_and(|id| !tab.frame_visible(id)), |el| {
                el.child(
                    Button::new("reveal-timing-record")
                        .xsmall()
                        .outline()
                        .label("Clear filters")
                        .tooltip("Show the selected record again in the list and timeline")
                        .on_click(move |_, w, cx| {
                            svc.dispatch(AppCommand::ClearFilter, Some(w), cx)
                        }),
                )
            })
            .when_some(model.as_ref(), |el, m| el.child(clock_readout(tab, m))),
    )
}
