//! One hop in decoding order. The left lane is slot-accurate, including
//! repeats and holes. The right lane lists each dependent picture once.

mod diagram;
mod reverse;
mod strip;
use diagram::{branches, lane, lane_header, page_range};
pub(super) use strip::{initial_view, render_strip};

use analyzer_app::{
    AppCommand, ReferenceCoverage, ReferenceGraph, ReferenceScope, ReferenceSlot, ReferenceUsage,
    SessionState,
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
    components::{readout, slots::StageShell},
    design::colors,
    stores::{AppServices, viewport::ReferenceViewport},
};

const PAGE: usize = 4;
const ROW: f32 = 28.;
const GAP: f32 = 4.;
const GUTTER: f32 = 30.;
const CENTER: f32 = 96.;

fn detail(graph: &ReferenceGraph<'_>) -> String {
    let mut text = graph.summary();
    if let Some(rps) = graph.picture.rps_summary() {
        text.push('\n');
        text.push_str(&rps);
    }
    text.push_str("\nL0 and L1 list candidates. Percentages show the visible area of this slice using each slot.\nBoth lists can cover the same area. Block scope shows which slots a locked pixel uses.");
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

/// Cropping changes the sample count independently of the cell count.
fn counts(area: ReferenceCoverage) -> String {
    format!(
        "{} / {} visible luma samples · {} / {} cells on the 4×4 grid",
        area.used, area.total, area.used_cells, area.total_cells
    )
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
        "\n{status} · Selected slice · {}",
        counts(coverage)
    ));
    if let Some(frame) = usage.and_then(|u| u.target(id)) {
        hint.push_str(&format!(
            "\nWhole picture · {} · {} across all slots, counted once",
            percent(frame),
            counts(frame)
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
            colors::warning()
        })
        .bg(if skipped {
            colors::bg_elevated()
        } else {
            colors::warning_dim()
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
            DpbAction::Added => ("Added", colors::audio()),
            DpbAction::Released => ("Released", colors::warning()),
            DpbAction::Retained => ("Retained", colors::text_secondary()),
            DpbAction::Remarked(_) => ("Changed marking", colors::config()),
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

fn scope_controls(
    services: &AppServices,
    scope: ReferenceScope,
    cell: Option<analyzer_core::model::PredictionCell>,
    tab: &SessionState,
    usage: Option<&ReferenceUsage>,
    graph: &ReferenceGraph<'_>,
    cx: &App,
) -> gpui::Div {
    let svc = services.clone();
    let picker = crate::components::segmented(
        "coverage-scope",
        "Evidence scope",
        scope,
        &[
            ("Block", ReferenceScope::Block),
            ("Picture", ReferenceScope::Picture),
            ("GOP", ReferenceScope::Gop),
        ],
        move |scope, w, cx| svc.dispatch(AppCommand::SetReferenceScope(Some(scope)), Some(w), cx),
    );
    let store = services.engine.read(cx);
    let label = match scope {
        ReferenceScope::Block => match (cell, tab.video_focus.probe) {
            (Some(info), Some((x, y))) => format!(
                "Decoded · ({x}, {y})  ·  {:?} · slice {}",
                info.mode,
                info.slice_index + 1
            ),
            (None, Some((x, y))) => format!("({x}, {y}) · No verified motion data at this pixel"),
            _ => "Lock a pixel on the picture to inspect motion here.".to_string(),
        },
        ReferenceScope::Picture => {
            let target = store
                .active_pair()
                .and_then(|pair| pair.comparison.reference().map(|_| pair.target))
                .or_else(|| {
                    super::paired::initial_slot(services, graph, cx)
                        .and_then(|s| s.target(graph.picture))
                });
            match target.and_then(|id| usage?.target(id).map(|area| (id, area))) {
                Some((id, area)) => format!("#{} · {} · {}", id.0, percent(area), counts(area)),
                _ => "Slice lists are parsed. Usage requires decoded blocks.".into(),
            }
        }
        ReferenceScope::Gop => {
            if let Some(scan) = store.active_reference_scan() {
                format!(
                    "{} pictures in scope · {}",
                    scan.frames.len(),
                    if scan.cancelled {
                        "partial scan"
                    } else if scan.truncated {
                        "bounded scan"
                    } else {
                        "scan results"
                    }
                )
            } else {
                "Scan GOPs to verify users and compare picture order.".into()
            }
        }
    };
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(picker.flex_none())
        .child(
            readout("reference-scope-result", label.clone())
                .min_w_0()
                .text_color(colors::text_secondary())
                .child(label),
        )
}

pub(super) fn render_graph(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
    usage: Option<&ReferenceUsage>,
    view: ReferenceViewport,
    lane_content: Option<gpui::Div>,
    cx: &App,
) -> AnyElement {
    let view = view.follow(graph.frame, graph.slice().map(|s| s.sub_unit_id));
    let viewport = services.viewport.clone();
    let store = services.engine.read(cx);
    let scope = tab.video_focus.graph.unwrap_or(ReferenceScope::Picture);
    let cell = super::paired::locked_cell(services, cx);
    let scan = store.active_reference_scan();
    let can_pair = matches!(
        store.active_decode_state(),
        Some(analyzer_decode::DecodeState::Ready(_))
    );
    let current = store.active_pair().and_then(|p| p.comparison.reference());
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
            let reference = ReferenceSlot {
                slice: slice_index,
                list,
                index,
            };
            let mut readout = slot_readout(tab, usage, reference, id, can_pair);
            if scope == ReferenceScope::Block {
                let measured = reference.observed(cell);
                let proof = match measured {
                    Some(true) => {
                        let mv = cell
                            .and_then(|c| reference.motion(c))
                            .expect("observed slot has a vector");
                        format!(
                            "Used · ({:+}, {:+}) px",
                            f32::from(mv.dx) / 4.,
                            f32::from(mv.dy) / 4.
                        )
                    }
                    Some(false) => "Unused here".to_owned(),
                    None => "Unmeasured".to_owned(),
                };
                readout.used = measured == Some(true);
                readout.label = format!("#{}  {proof}", id.0);
                readout.hint = format!("{proof}\n{}", readout.hint);
            } else if let Some(coverage) = usage.and_then(|u| u.slot(slice_index, list, index)) {
                readout.label = format!(
                    "#{} · {} {}",
                    id.0,
                    if coverage.used > 0 { "Used" } else { "Unused" },
                    percent(coverage)
                );
            } else {
                readout.label = format!("#{} · Candidate", id.0);
            }
            confirmed.push(readout.used);
            let btn = Button::new(("graph-slot", i))
                .label(format!("{slot}   {}", readout.label))
                .xsmall()
                .outline()
                .w_full()
                .h(px(ROW))
                .tooltip(readout.hint);
            let button = if can_pair {
                let engine = services.engine.clone();
                btn.selected(current == Some(reference))
                    .toggled(current == Some(reference))
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |store, cx| store.compare_reference(reference, cx));
                    })
            } else {
                jump(services, btn, EntityAnchor::Frame(id))
            };
            left.push(button.into_any_element());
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
        .bg(colors::field_dim())
        .border_1()
        .border_color(colors::field())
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
        .child(lane_header(
            services,
            view,
            0,
            slots,
            if scope == ReferenceScope::Block {
                "Block sources"
            } else {
                "Slice sources"
            },
        ))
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
        .h(px((left.len().max(right.len()).max(1) as f32
            * (ROW + GAP))
            .max(90.)))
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
        "Source → current picture → later users. Solid lines show measured use. Dashed lines show list membership only."
    };
    let scan_note = if store.scan_running() {
        "Measuring later pictures. Stop to keep completed results."
    } else if scan.is_some_and(|s| s.anchor == graph.frame && s.region.is_some()) {
        "≈ counts samples projected into the cell captured at scan start. Percentages use visible luma samples."
    } else if scan.is_some() {
        "Left percentages cover the selected slice. Right percentages cover each later picture. A sample can use both lists."
    } else if cell.is_some() {
        "Scan GOPs to measure direct users and estimate overlap with the locked cell."
    } else if usage.is_some() && tab.video_focus.probe.is_none() {
        "Scan GOPs to measure direct users. Lock a pixel first to include an overlap estimate."
    } else {
        "Scan GOPs to measure which later pictures use this one."
    };
    let body = div()
        .id("reference-diagram")
        .size_full()
        .overflow_scroll()
        .child(
            div()
                .w_full()
                .min_w(px(584.))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .text_xs()
                .child(scope_controls(services, scope, cell, tab, usage, graph, cx))
                .when_some(scan, |el, data| {
                    el.child(reverse::summary(services, graph, view, data))
                })
                .child(heading)
                .child(lines)
                .child(
                    readout("reference-legend", note)
                        .text_color(colors::text_secondary())
                        .child(note),
                )
                .child(
                    readout("reference-scan-note", scan_note)
                        .text_color(colors::text_secondary())
                        .child(scan_note),
                )
                .children(lane_content)
                .child(reference_buffer(services, tab, graph)),
        );
    let close = services.clone();
    let mut shell = StageShell::new(body)
        .header_left(
            Button::new("return-to-picture")
                .icon(IconName::ChevronLeft)
                .label("Close")
                .xsmall()
                .outline()
                .on_click(move |_, w, cx| {
                    close.dispatch(AppCommand::SetReferenceScope(None), Some(w), cx);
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
    shell.into_any_element()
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
                used_cells: used.div_ceil(16),
                total_cells: 625,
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
