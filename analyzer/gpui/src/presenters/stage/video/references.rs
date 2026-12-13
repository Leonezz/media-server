//! One hop in decoding order. The left lane is slot-accurate, including
//! repeats and holes. The right lane lists each dependent picture once.

mod reverse;

use analyzer_app::{
    AppCommand, ReferenceCoverage, ReferenceGraph, ReferenceSlot, ReferenceUsage, SessionState,
};
use analyzer_core::{DpbAction, EntityAnchor, FrameId};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, PathBuilder,
    StatefulInteractiveElement as _, Styled, assets::IconName, canvas, div, point,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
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
    text.push_str("\nL0 and L1 list candidates. Percentages show the visible area of this slice using each slot.\nBoth lists can cover the same area. Lock a pixel in Blocks to inspect its references.");
    text
}

/// Preserve the difference between no use, a small measured area, and no data.
fn percent(area: ReferenceCoverage) -> String {
    if area.used == 0 {
        return "0%".into();
    }
    if area.used == area.total {
        return "100%".into();
    }
    let pct = 100. * area.used as f64 / area.total as f64;
    if pct < 0.1 {
        "<0.1%".into()
    } else if pct > 99.9 {
        ">99.9%".into()
    } else {
        format!("{pct:.1}%")
    }
}

struct SlotReadout {
    label: String,
    hint: String,
    used: bool,
}

fn slot_readout(
    tab: &SessionState,
    usage: Option<&ReferenceUsage>,
    slot: ReferenceSlot,
    id: FrameId,
    paired: bool,
) -> SlotReadout {
    let ReferenceSlot { slice, list, index } = slot;
    let action = if paired { "Compare with" } else { "Open" };
    let mut hint = format!("L{list}[{index}] · {action} {}", location(tab, id));
    let Some(coverage) = usage.and_then(|u| u.slot(slice, list, index)) else {
        hint.push_str("\nCandidate · No verified coverage for this slice.");
        return SlotReadout {
            label: format!("#{} · Unknown", id.0),
            hint,
            used: false,
        };
    };
    let label = format!("#{} · {}", id.0, percent(coverage));
    let status = if coverage.used == 0 {
        "Unused in this slot"
    } else {
        "Used"
    };
    hint.push_str(&format!(
        "\n{status} · {} / {} visible luma samples in this slice",
        coverage.used, coverage.total
    ));
    if let Some(frame) = usage.and_then(|u| u.target(id)) {
        hint.push_str(&format!(
            "\nWhole picture · {} ({} / {} samples across all slots, counted once)",
            percent(frame),
            frame.used,
            frame.total
        ));
    }
    SlotReadout {
        label,
        hint,
        used: coverage.used > 0,
    }
}

fn location(tab: &SessionState, id: FrameId) -> String {
    let mut text = format!("frame #{}", id.0);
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
        show_all_candidates: false,
    }
}

pub(super) fn render_strip(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
    usage: Option<&ReferenceUsage>,
    cx: &App,
) -> AnyElement {
    let pairing = services
        .engine
        .read(cx)
        .active_reference()
        .map(|pair| pair.slot);
    let slice_index = pairing.map(|s| s.slice).or(graph.slice_index);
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
    if let Some(i) = slice_index
        && let Some(slice) = graph.picture.slices.get(i)
    {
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
                strip = if let Some(id) = id {
                    let slot = ReferenceSlot {
                        slice: i,
                        list,
                        index,
                    };
                    let readout = slot_readout(tab, usage, slot, *id, pairing.is_some());
                    let button = Button::new((
                        if list == 0 {
                            "reference-l0"
                        } else {
                            "reference-l1"
                        },
                        index,
                    ))
                    .xsmall()
                    .flex_none();
                    if let Some(active) = pairing {
                        let engine = services.engine.clone();
                        let button = button
                            .label(format!("[{index}] {}", readout.label))
                            .tooltip(readout.hint)
                            .selected(slot == active)
                            .on_click(move |_, _, cx| {
                                engine.update(cx, |store, cx| store.compare_reference(slot, cx));
                            });
                        strip.child(if slot == active {
                            button.primary()
                        } else {
                            button.outline()
                        })
                    } else {
                        strip.child(jump(
                            services,
                            button.outline().label(readout.label).tooltip(readout.hint),
                            EntityAnchor::Frame(*id),
                        ))
                    }
                } else {
                    strip.child(missing(graph, format!("L{list}[{index}]"), true))
                };
            }
        }
    }
    let row = div()
        .w_full()
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .child(strip);
    let engine = services.engine.clone();
    if pairing.is_some() {
        return row
            .child(
                Button::new("close-reference-pair")
                    .label("Close pair")
                    .xsmall()
                    .outline()
                    .flex_none()
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |store, cx| store.clear_reference(cx));
                    }),
            )
            .into_any_element();
    }
    row.when_some(
        super::paired::initial_slot(services, graph, cx),
        |row, slot| {
            row.child(
                Button::new("pair-reference")
                    .label("Pair reference")
                    .xsmall()
                    .outline()
                    .flex_none()
                    .tooltip("Keep this picture open and compare one L0 or L1 reference beside it")
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |store, cx| store.compare_reference(slot, cx));
                    }),
            )
        },
    )
    .child(
        Button::new("reference-graph")
            .label("Reference graph")
            .xsmall()
            .outline()
            .flex_none()
            .tooltip("Inspect slice coverage and the frames listing this picture as a candidate")
            .on_click(move |_, _, cx| {
                viewport.update(cx, |vp, cx| {
                    vp.video.reference_graph = Some(view);
                    cx.notify();
                })
            }),
    )
    .into_any_element()
}

// Arrows point to the reference. Separate the endpoints on the center
// node so overlapping lines cannot make an unused slot look confirmed.
fn branches(confirmed: Vec<bool>, right_lane: bool) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let w = f32::from(bounds.size.width);
            let mid = f32::from(bounds.size.height) / 2.;
            let at = |x, y| bounds.origin + point(px(x), px(y));
            for (i, &used) in confirmed.iter().enumerate() {
                let row = i as f32 - (confirmed.len() - 1) as f32 / 2.;
                let outer = mid + row * (ROW + GAP);
                let inner = mid + row * 12.;
                let (from, to) = if right_lane {
                    (outer, inner)
                } else {
                    (inner, outer)
                };
                let mut path = PathBuilder::stroke(px(1.5));
                if used {
                    path.move_to(at(w, from));
                    path.line_to(at(7., to));
                } else {
                    let length = (w - 7.).hypot(to - from);
                    let along =
                        |d: f32| at(w - (w - 7.) * d / length, from + (to - from) * d / length);
                    let mut d = 0.;
                    while d < length {
                        path.move_to(along(d));
                        path.line_to(along((d + 4.).min(length)));
                        d += 7.;
                    }
                }
                path.move_to(at(7., to));
                path.line_to(at(1., to));
                path.move_to(at(6., to - 4.));
                path.line_to(at(1., to));
                path.line_to(at(6., to + 4.));
                if let Ok(path) = path.build() {
                    window.paint_path(
                        path,
                        if used {
                            colors::config_cyan()
                        } else {
                            colors::text_secondary()
                        },
                    );
                }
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
    label: &'static str,
) -> impl IntoElement {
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
                    vp.video.reference_graph = Some(dest);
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

fn reference_buffer(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
) -> impl IntoElement {
    let dpb = &graph.picture.dpb;
    let heading = format!(
        "Reference DPB  {} → {}  ·  {}",
        dpb.before.len(),
        dpb.after.len(),
        dpb.marking
    );
    let chips = dpb.changes().map(|change| {
        let id = change.entry.frame;
        let (action, color) = match change.kind {
            DpbAction::Added => ("Added", colors::audio_emerald()),
            DpbAction::Released => ("Released", colors::warn_amber()),
            DpbAction::Retained => ("Retained", colors::text_secondary()),
            DpbAction::Remarked(_) => ("Changed marking", colors::config_cyan()),
        };
        let button = Button::new(("dpb-frame", id.0 as usize))
            .xsmall()
            .outline()
            .label(change.to_string())
            .text_color(color)
            .tooltip(format!("{action} · {}", location(tab, id)));
        jump(services, button, EntityAnchor::Frame(id))
    });
    div()
        .flex()
        .flex_col()
        .gap_1()
        .pt_2()
        .border_t_1()
        .border_color(colors::border())
        .child(div().id("reference-dpb").child(heading).tooltip(|w, cx| {
            Tooltip::new("Decoded picture buffer before and after reference marking. + added, − released, ST short term, LT long term. AVC shows FrameNum or LongTermFrameIdx. Retention alone does not establish use.").build(w, cx)
        }))
        .child(div().flex().flex_wrap().gap_1().children(chips))
}

pub(super) fn render_graph(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
    usage: Option<&ReferenceUsage>,
    mut view: ReferenceViewport,
    contributions: Vec<StageSlotContribution>,
    cx: &App,
) -> AnyElement {
    let current = initial_view(tab, graph);
    if view.frame != current.frame || view.slice != current.slice {
        view = current;
    }
    let viewport = services.viewport.clone();
    let store = services.engine.read(cx);
    let scan = store.active_reference_scan();
    let users = scan
        .map(|data| data.users(graph.frame))
        .filter(|_| !view.show_all_candidates);
    let right_count = users.map_or(graph.dependents.len(), |ids| ids.len());
    let slice = graph.slice();
    let slots = slice.map_or(0, |s| s.lists[0].len() + s.lists[1].len());
    let range = page_range(view.pages[0], slots);
    let mut left = Vec::new();
    let mut confirmed = Vec::with_capacity(range.len());
    if let (Some(slice_index), Some(slice)) = (graph.slice_index, slice) {
        for i in range {
            let list = usize::from(i >= slice.lists[0].len());
            let index = if list == 0 {
                i
            } else {
                i - slice.lists[0].len()
            };
            let slot = format!("L{list}[{index}]");
            let Some(id) = slice.lists[list][index] else {
                confirmed.push(false);
                left.push(missing(graph, slot, false));
                continue;
            };
            let readout = slot_readout(
                tab,
                usage,
                ReferenceSlot {
                    slice: slice_index,
                    list,
                    index,
                },
                id,
                false,
            );
            confirmed.push(readout.used);
            let btn = Button::new(("graph-slot", i))
                .label(format!("{slot}   {}", readout.label))
                .small()
                .outline()
                .w_full()
                .h(px(ROW))
                .tooltip(readout.hint);
            left.push(jump(services, btn, EntityAnchor::Frame(id)).into_any_element());
        }
    }
    let mut right = Vec::new();
    let mut verified = Vec::new();
    for i in page_range(view.pages[1], right_count) {
        let (id, candidate_slice) = if let Some(ids) = users {
            (ids[i], None)
        } else if let Some((id, unit)) = graph.dependent_target(i) {
            (id, Some(unit))
        } else {
            continue;
        };
        let row = reverse::readout(tab, scan, graph.frame, id, candidate_slice);
        verified.push(row.used);
        let btn = Button::new(("graph-dependent", id.0 as usize))
            .label(row.label)
            .small()
            .outline()
            .w_full()
            .h(px(ROW))
            .tooltip(row.hint);
        right.push(jump(services, btn, row.anchor).into_any_element());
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
    let heading = div()
        .w_full()
        .flex()
        .items_center()
        .text_color(colors::text_secondary())
        .child(lane_header(services, view, 0, slots, "Slice coverage"))
        .child(
            div()
                .w(px(CENTER + GUTTER * 2.))
                .text_center()
                .child("Selected picture"),
        )
        .child(lane_header(
            services,
            view,
            1,
            right_count,
            if users.is_some() {
                "Direct users in scan"
            } else {
                "Listed by"
            },
        ));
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
        .child(branches(confirmed, false))
        .child(center)
        .child(branches(verified, true))
        .child(lane(
            right,
            if users.is_some() {
                "No verified users in this scan"
            } else {
                "No later frame lists this picture"
            },
        ));
    let note = if graph.picture.skipped_rasl() {
        "RASL skipped at random access. Earlier candidates can be outside the capture."
    } else {
        "Solid arrows show verified use. Dashed arrows show candidate links. Hover a slot for whole-picture coverage."
    };
    let body = div()
        .id("reference-diagram")
        .size_full()
        .overflow_scroll()
        .child(
            div()
                .w_full()
                .min_w(px(640.))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .text_xs()
                .when_some(scan, |el, data| el.child(reverse::summary(services, graph, view, data)))
                .child(heading)
                .child(lines)
                .child(div().text_color(colors::text_secondary()).child(note))
                .child(div().text_color(colors::text_secondary()).child(if scan.is_some_and(|s| s.anchor == graph.frame && s.region.is_some()) {
                    "Percentages cover a slice on the left and a picture on the right. ≈ counts samples projected into the locked cell."
                } else if scan.is_some() {
                    "Left percentages cover the selected slice. Right percentages cover each later picture. A sample can use both lists."
                } else {
                    "Scan GOPs to measure direct users. Lock a pixel in Picture first to estimate overlap with its cell."
                }))
                .child(reference_buffer(services, tab, graph)),
        );
    let engine = services.engine.clone();
    let mut shell = StageShell::new(body)
        .header_left(
            Button::new("return-to-picture")
                .icon(IconName::ChevronLeft)
                .label("Picture")
                .xsmall()
                .outline()
                .on_click(move |_, _, cx| {
                    if engine.read(cx).scan_running() {
                        engine.update(cx, |store, cx| store.clear_scan(cx));
                    }
                    viewport.update(cx, |vp, cx| {
                        vp.video.reference_graph = None;
                        cx.notify();
                    })
                }),
        )
        .header_left(div().text_xs().child("Reference graph"))
        .header_left(reverse::controls(services, view, cx));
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
    fn a_listed_frame_without_verified_coverage_stays_unknown() {
        use analyzer_app::SessionId;
        use analyzer_core::{AnalysisSession, demo};

        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        let addr = ReferenceSlot {
            slice: 1,
            list: 0,
            index: 2,
        };
        let slot = slot_readout(&tab, None, addr, FrameId(3), false);
        assert!(!slot.used);
        assert_eq!(slot.label, "#3 · Unknown");
        assert!(slot.hint.contains("L0[2] · Open frame #3"));
        let paired = slot_readout(&tab, None, addr, FrameId(3), true);
        assert!(paired.hint.contains("L0[2] · Compare with frame #3"));
    }

    #[test]
    fn rounded_coverage_reserves_zero_and_full_for_exact_counts() {
        let label = |used| {
            percent(ReferenceCoverage {
                used,
                total: 10_000,
            })
        };
        assert_eq!(label(0), "0%");
        assert_eq!(label(1), "<0.1%");
        assert_eq!(label(3250), "32.5%");
        assert_eq!(label(9999), ">99.9%");
        assert_eq!(label(10_000), "100%");
    }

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
