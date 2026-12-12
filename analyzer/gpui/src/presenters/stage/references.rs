//! One hop in decoding order. The left lane is slot-accurate, including
//! repeats and holes. The right lane lists each dependent picture once.

use analyzer_app::{AppCommand, ReferenceGraph, SessionState};
use analyzer_core::{EntityAnchor, FrameId};
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, PathBuilder,
    StatefulInteractiveElement as _, Styled, assets::IconName, canvas, div, point,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
};

use crate::{
    slots::{StageShell, StageSlotContribution},
    stores::{AppServices, viewport::ReferenceViewport},
    theme::colors,
};

const PAGE: usize = 4;
const ROW: f32 = 32.;
const GAP: f32 = 6.;
const GUTTER: f32 = 36.;
const CENTER: f32 = 112.;

fn detail(graph: &ReferenceGraph<'_>) -> String {
    let mut text = graph.summary();
    if let Some(rps) = graph.picture.rps_summary() {
        text.push('\n');
        text.push_str(&rps);
    }
    text.push_str("\nL0 and L1 are candidate lists.");
    if matches!(
        graph.picture.details,
        analyzer_core::PictureDetails::Hevc { .. }
    ) {
        text.push_str(" On a decoded HEVC frame, enable Blocks and lock a pixel to see which references it uses.");
    }
    text
}

fn location(tab: &SessionState, id: FrameId) -> String {
    let mut text = format!("Open frame #{}", id.0);
    if let Some(picture) = tab.session.picture_references(id) {
        text.push_str(&format!(" · POC {}", picture.poc));
    }
    if !tab.frame_visible(id) {
        text.push_str(" · Hidden by the current filter");
    }
    text
}

fn jump(services: &AppServices, button: Button, target: EntityAnchor) -> Button {
    let services = services.clone();
    button.on_click(move |_, window, cx| {
        services.dispatch(AppCommand::SelectAnchor(target), Some(window), cx);
    })
}

fn missing(graph: &ReferenceGraph<'_>, slot: String, compact: bool) -> AnyElement {
    let skipped = graph.picture.skipped_rasl();
    let reason = if skipped {
        "Unavailable at random access. This RASL picture is skipped."
    } else {
        "No matching reference picture in the current decoding chain."
    };
    let explanation = format!("{slot} · {reason}");
    div()
        .id(gpui::SharedString::from(format!(
            "missing-reference-{slot}"
        )))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .text_color(if skipped {
            colors::text_secondary()
        } else {
            colors::warn_amber()
        })
        .bg(if skipped {
            colors::bg_elevated()
        } else {
            colors::warn_amber_dim()
        })
        .when(compact, |el| el.h(px(20.)).px_2())
        .when(!compact, |el| el.w_full().h(px(ROW)))
        .child(if compact {
            "?".to_owned()
        } else if skipped {
            format!("{slot}  ·  Skipped")
        } else {
            format!("{slot}  ·  Missing")
        })
        .tooltip(move |window, cx| Tooltip::new(explanation.clone()).build(window, cx))
        .into_any_element()
}

fn initial_view(tab: &SessionState, graph: &ReferenceGraph<'_>) -> ReferenceViewport {
    ReferenceViewport {
        source: tab.session.source_id,
        frame: graph.frame,
        slice: graph.slice().map(|s| s.sub_unit_id),
        pages: [0, 0],
    }
}

pub(super) fn render_strip(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
) -> AnyElement {
    let viewport = services.viewport.clone();
    let view = initial_view(tab, graph);
    let tooltip = detail(graph);
    let mut strip = div()
        .id(("video-reference-lists", graph.frame.0 as usize))
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap_1()
        .overflow_x_scroll()
        .child(
            div()
                .id("reference-summary")
                .flex_none()
                .whitespace_nowrap()
                .text_color(colors::text_secondary())
                .child(graph.picture.to_string())
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx)),
        );
    if let (Some(i), Some(slice)) = (graph.slice_index, graph.slice()) {
        strip = strip.child(div().flex_none().whitespace_nowrap().child(format!(
            "· Slice {}/{} · {:?}{}",
            i + 1,
            graph.picture.slices.len(),
            slice.slice_type,
            if slice.dependent { " (dependent)" } else { "" }
        )));
        for (list, slots) in slice
            .lists
            .iter()
            .enumerate()
            .filter(|(_, list)| !list.is_empty())
        {
            strip = strip.child(
                div()
                    .flex_none()
                    .ml_1()
                    .text_color(colors::config_cyan())
                    .child(format!("L{list}")),
            );
            for (index, id) in slots.iter().enumerate() {
                let slot = format!("L{list}[{index}]");
                strip = if let Some(id) = id {
                    strip.child(jump(
                        services,
                        Button::new((
                            if list == 0 {
                                "reference-l0"
                            } else {
                                "reference-l1"
                            },
                            index,
                        ))
                        .xsmall()
                        .outline()
                        .flex_none()
                        .label(format!("#{}", id.0))
                        .tooltip(format!("{slot} · {}", location(tab, *id))),
                        EntityAnchor::Frame(*id),
                    ))
                } else {
                    strip.child(missing(graph, slot, true))
                };
            }
        }
    }
    div()
        .w_full()
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .child(strip)
        .child(
            Button::new("reference-graph")
                .label("Reference graph")
                .xsmall()
                .outline()
                .flex_none()
                .tooltip("Explore this slice’s candidates and the frames listing this picture")
                .on_click(move |_, _, cx| {
                    viewport.update(cx, |vp, cx| {
                        vp.reference_graph = Some(view);
                        cx.notify();
                    })
                }),
        )
        .into_any_element()
}

// Layout centers each stack on the same axis. Keep one branch per visible
// slot so two slots pointing to the same frame remain distinguishable.
fn branches(count: usize, outgoing: bool) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            if count == 0 {
                return;
            }
            let w = f32::from(bounds.size.width);
            let mid = f32::from(bounds.size.height) / 2.;
            let at = |x, y| bounds.origin + point(px(x), px(y));
            let mut path = PathBuilder::stroke(px(1.25));
            for i in 0..count {
                let y = mid + (i as f32 - (count - 1) as f32 / 2.) * (ROW + GAP);
                let (left, right) = if outgoing { (mid, y) } else { (y, mid) };
                path.move_to(at(0., left));
                path.line_to(at(w * 0.5, left));
                path.line_to(at(w * 0.5, right));
                path.line_to(at(w - 1., right));
                path.move_to(at(w - 6., right - 4.));
                path.line_to(at(w - 1., right));
                path.line_to(at(w - 6., right + 4.));
            }
            if let Ok(path) = path.build() {
                window.paint_path(
                    path,
                    if outgoing {
                        colors::accent_blue()
                    } else {
                        colors::config_cyan()
                    },
                );
            }
        },
    )
    .h_full()
    .w(px(GUTTER))
    .flex_none()
}

fn page_range(page: usize, count: usize) -> std::ops::Range<usize> {
    let start = page.min(count.saturating_sub(1) / PAGE) * PAGE;
    start..start.saturating_add(PAGE).min(count)
}

fn lane_header(
    services: &AppServices,
    view: ReferenceViewport,
    lane: usize,
    count: usize,
) -> impl IntoElement {
    let label = if lane == 0 { "Candidates" } else { "Listed by" };
    let range = page_range(view.pages[lane], count);
    let step = |next: bool| {
        let viewport = services.viewport.clone();
        let mut dest = view;
        let page = range.start / PAGE;
        dest.pages[lane] = if next {
            page + 1
        } else {
            page.saturating_sub(1)
        };
        Button::new(("references-page", lane * 2 + usize::from(next)))
            .xsmall()
            .ghost()
            .icon(if next {
                IconName::ChevronRight
            } else {
                IconName::ChevronLeft
            })
            .disabled(if next {
                range.end == count
            } else {
                range.start == 0
            })
            .tooltip(if next { "Next page" } else { "Previous page" })
            .on_click(move |_, _, cx| {
                viewport.update(cx, |vp, cx| {
                    vp.reference_graph = Some(dest);
                    cx.notify();
                })
            })
    };
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap_1()
        .child(if count > PAGE {
            format!("{label}  {}–{}/{count}", range.start + 1, range.end)
        } else {
            format!("{label}  ·  {count}")
        })
        .when(count > PAGE, |el| {
            el.child(div().flex().child(step(false)).child(step(true)))
        })
}

fn lane(nodes: Vec<AnyElement>, empty: &'static str) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(GAP))
        .when(nodes.is_empty(), |el| {
            el.child(
                div()
                    .text_center()
                    .text_color(colors::text_secondary())
                    .child(empty),
            )
        })
        .children(nodes)
}

pub(super) fn render_graph(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
    mut view: ReferenceViewport,
    contributions: Vec<StageSlotContribution>,
) -> AnyElement {
    let current = initial_view(tab, graph);
    if view.frame != current.frame || view.slice != current.slice {
        view = current;
    }
    let viewport = services.viewport.clone();
    let slice = graph.slice();
    let slots = slice.map_or(0, |s| s.lists[0].len() + s.lists[1].len());
    let range = page_range(view.pages[0], slots);
    let mut left = Vec::new();
    if let Some(slice) = slice {
        for i in range {
            let list = usize::from(i >= slice.lists[0].len());
            let index = if list == 0 {
                i
            } else {
                i - slice.lists[0].len()
            };
            let slot = format!("L{list}[{index}]");
            let Some(id) = slice.lists[list][index] else {
                left.push(missing(graph, slot, false));
                continue;
            };
            let btn = Button::new(("graph-slot", i))
                .label(format!("{slot}   #{}", id.0))
                .small()
                .outline()
                .w_full()
                .h(px(ROW))
                .tooltip(location(tab, id));
            left.push(jump(services, btn, EntityAnchor::Frame(id)).into_any_element());
        }
    }
    let mut right = Vec::new();
    for i in page_range(view.pages[1], graph.dependents.len()) {
        if let Some((id, unit)) = graph.dependent_target(i) {
            let Some(picture) = tab.session.picture_references(id) else {
                continue;
            };
            let btn = Button::new(("graph-dependent", i))
                .label(format!("#{}   POC {}", id.0, picture.poc))
                .small()
                .outline()
                .w_full()
                .h(px(ROW))
                .tooltip(format!(
                    "{} · Jump to the first slice listing #{}",
                    location(tab, id),
                    graph.frame.0
                ));
            right.push(jump(services, btn, EntityAnchor::SubUnit(unit)).into_any_element());
        }
    }
    let tooltip = detail(graph);
    let center = div()
        .id("selected-picture")
        .w(px(CENTER))
        .flex_none()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_1()
        .py_2()
        .bg(colors::accent_blue_dim())
        .border_1()
        .border_color(colors::accent_blue())
        .rounded_md()
        .child(
            div()
                .text_sm()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(format!("#{}", graph.frame.0)),
        )
        .child(format!("POC {}", graph.picture.poc))
        .when_some(slice, |el, s| el.child(format!("{:?} slice", s.slice_type)))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx));
    let incoming = left.len();
    let heading = div()
        .w_full()
        .flex()
        .items_center()
        .text_color(colors::text_secondary())
        .child(lane_header(services, view, 0, slots))
        .child(
            div()
                .w(px(CENTER + GUTTER * 2.))
                .text_center()
                .child("Selected picture"),
        )
        .child(lane_header(services, view, 1, graph.dependents.len()));
    let lines = div()
        .w_full()
        .h(px(PAGE as f32 * (ROW + GAP)))
        .flex()
        .items_center()
        .child(lane(
            left,
            if slice.is_none() {
                "Select a slice"
            } else {
                "No active references"
            },
        ))
        .child(branches(incoming, false))
        .child(center)
        .child(branches(right.len(), true))
        .child(lane(right, "No later frame lists this picture"));
    let note = if graph.picture.skipped_rasl() {
        "RASL skipped at random access. Earlier candidates can be outside the capture."
    } else {
        "Arrows show candidate references from slice headers. Select a frame to follow the link."
    };
    let body = div()
        .id("reference-diagram")
        .size_full()
        .overflow_scroll()
        .child(
            div()
                .w_full()
                .min_w(px(548.))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .text_xs()
                .child(heading)
                .child(lines)
                .child(div().text_color(colors::text_secondary()).child(note)),
        );
    let mut shell = StageShell::new(body)
        .header_left(
            Button::new("return-to-picture")
                .icon(IconName::ChevronLeft)
                .label("Picture")
                .xsmall()
                .outline()
                .on_click(move |_, _, cx| {
                    viewport.update(cx, |vp, cx| {
                        vp.reference_graph = None;
                        cx.notify();
                    })
                }),
        )
        .header_left(div().text_xs().child("Reference graph"));
    if let Some(index) = graph.slice_index {
        let slices = &graph.picture.slices;
        let step = |next: bool| {
            let target = if next {
                slices.get(index + 1)
            } else {
                index.checked_sub(1).and_then(|i| slices.get(i))
            };
            let btn = Button::new(("graph-slice", usize::from(next)))
                .ghost()
                .xsmall()
                .icon(if next {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronLeft
                })
                .tooltip(if next { "Next slice" } else { "Previous slice" });
            match target {
                Some(slice) => jump(services, btn, EntityAnchor::SubUnit(slice.sub_unit_id)),
                None => btn.disabled(true),
            }
        };
        shell = shell
            .header_right(step(false))
            .header_right(
                div()
                    .text_xs()
                    .child(format!("Slice {} / {}", index + 1, slices.len())),
            )
            .header_right(step(true));
    } else if let Some(first) = graph.picture.slices.first() {
        shell = shell.header_right(jump(
            services,
            Button::new("graph-first-slice")
                .label("Open first slice")
                .xsmall(),
            EntityAnchor::SubUnit(first.sub_unit_id),
        ));
    }
    shell.with_contributions(contributions).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_pages_cover_each_slot_once_and_clamp_after_replay() {
        for n in [0, 1, PAGE, PAGE + 1, PAGE * 3, 65] {
            let indices = (0..n.div_ceil(PAGE)).flat_map(|i| page_range(i, n));
            assert!(indices.eq(0..n));
        }
        assert_eq!(page_range(2, 0), 0..0);
        assert_eq!(page_range(3, PAGE + 1), PAGE..PAGE + 1);
    }
}
