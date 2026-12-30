//! One hop in decoding order. The left lane is slot-accurate, including
//! repeats and holes. The right lane lists each dependent picture once.

mod diagram;
use diagram::Evidence;
mod reverse;
pub(super) use reverse::extent;
mod strip;
use std::borrow::Cow;

use analyzer_app::{
    AppCommand, ReferenceCoverage, ReferenceGraph, ReferenceProbe, ReferenceSamples,
    ReferenceScope, ReferenceSlot, ReferenceUsage, SessionState, SlotObservation,
};
use analyzer_core::{DpbAction, EntityAnchor, FrameId, ReferenceSource};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, PathBuilder,
    StatefulInteractiveElement as _, Styled, assets::IconName, canvas, div, point,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{Disableable as _, Sizable as _, button::Button, tooltip::Tooltip};
use rust_i18n::t;
pub(super) use strip::controls;

use crate::{
    components::readout,
    design::{colors, metrics},
    stores::{AppServices, engine_store::ReferenceWindow},
};

pub(super) fn scan_status(
    status: analyzer_runtime::reference_scan::ScanStatus,
) -> Cow<'static, str> {
    use analyzer_runtime::reference_scan::ScanStatus::*;
    match status {
        Unscanned => t!("ref_unscanned"),
        Verified => t!("ref_verified"),
        NoReferences => t!("video_no_ref"),
        MissingReferences => t!("ref_missing_ref"),
        Damaged => t!("ref_damaged"),
        Unavailable => t!("ref_unavailable"),
        ReplayLimit => t!("ref_restricted"),
    }
}

fn detail(window: &ReferenceWindow<'_>, measured: bool) -> String {
    let graph = &window.graph;
    let mut text = graph.summary();
    if let Some(rps) = graph.picture.rps_summary() {
        text.push('\n');
        text.push_str(&rps);
    }
    if window.can_probe {
        text.push_str(&t!("ref_lists_help"));
    } else if measured {
        text.push('\n');
        text.push_str(&t!("ref_cu_usage"));
    } else {
        text.push('\n');
        text.push_str(&t!("ref_candidates_only"));
    }
    text
}

/// Preserve the difference between no use, a small measured area, and no data.
fn percent(area: ReferenceCoverage) -> String {
    fraction_label(area.used, area.total, 1)
}

pub(super) fn fraction_label(used: u64, total: u64, precision: usize) -> String {
    if total == 0 || used > total {
        return "—".into();
    }
    if used == 0 {
        return "0%".into();
    }
    if used == total {
        return "100%".into();
    }
    let limit = 10_f64.powi(-(precision as i32));
    let pct = 100. * used as f64 / total as f64;
    if pct < limit {
        format!("<{limit:.precision$}%")
    } else if pct > 100. - limit {
        format!(">{:.precision$}%", 100. - limit)
    } else {
        format!("{pct:.precision$}%")
    }
}

pub(super) fn sample_unit(area: ReferenceCoverage) -> String {
    match area.samples {
        ReferenceSamples::Luma => t!("ref_samples_luma"),
        ReferenceSamples::ColourPlane(id) => t!("ref_samples_plane", id = id),
        ReferenceSamples::AllColourPlanes => t!("ref_samples_all"),
    }
    .into_owned()
}

/// Cropping changes the sample count independently of the cell count.
fn counts(area: ReferenceCoverage) -> String {
    t!(
        "ref_coverage",
        unit = sample_unit(area),
        used = area.used,
        total = area.total,
        cells = area.used_cells,
        total_cells = area.total_cells
    )
    .into_owned()
}

struct SlotReadout {
    label: String,
    hint: String,
    evidence: Evidence,
}

fn slot_readout(
    tab: &SessionState,
    usage: Option<&ReferenceUsage>,
    slot: ReferenceSlot,
    id: FrameId,
    paired: bool,
) -> SlotReadout {
    let ReferenceSlot { slice, list, index } = slot;
    let action = if paired {
        t!("ref_pair")
    } else {
        t!("ref_decode_first")
    };
    let mut hint = format!("L{list}[{index}] · {action} {}", location(tab, id));
    let Some(coverage) = usage.and_then(|u| u.slot(slice, list, index)) else {
        hint.push_str(&t!("ref_no_coverage"));
        return SlotReadout {
            label: t!("ref_unmeasured").into(),
            hint,
            evidence: Evidence::Listed,
        };
    };
    let label = format!(
        "{} {}",
        if coverage.used == 0 {
            t!("ref_unused")
        } else {
            t!("ref_use")
        },
        percent(coverage)
    );
    let status = if coverage.used == 0 {
        t!("ref_slot_unused")
    } else {
        t!("ref_used")
    };
    hint.push_str(&t!(
        "ref_slice_usage",
        frame = status,
        coverage = counts(coverage)
    ));
    if let Some(frame) = usage.and_then(|u| u.target(id)) {
        hint.push_str(&t!(
            "ref_frame_usage",
            frame = percent(frame),
            coverage = counts(frame)
        ));
    }
    SlotReadout {
        label,
        hint,
        evidence: Evidence::measured(coverage.used > 0),
    }
}

fn location(tab: &SessionState, id: FrameId) -> String {
    let mut text = t!("status_frame", frame = id.0).into_owned();
    if let Some(picture) = tab.session.picture_references(id) {
        text.push_str(&format!(" · POC {}", picture.poc));
    }
    if !tab.frame_visible(id) {
        text.push_str(&t!("ref_hidden"));
    }
    text
}

fn jump(services: &AppServices, button: Button, command: AppCommand) -> Button {
    let services = services.clone();
    button.on_click(move |_, window, cx| {
        services.dispatch(command.clone(), Some(window), cx);
    })
}

/// Keep listed dependents distinct from confirmed users. Reuse the graph's
/// reverse edge labels, including unmeasured, verified zero and partial scans.
pub(super) fn candidates(
    services: &AppServices,
    store: &crate::stores::EngineStore,
) -> Option<gpui::Div> {
    use crate::{
        components::data::action_row,
        widgets::inspector::{disclosure, group, note, stack},
    };
    let graph = store.reference_window(None)?.graph;
    let count = graph.dependents.len();
    if count == 0 {
        return None;
    }
    let tab = store.active_tab();
    let scan = store.active_reference_scan();
    let mut body = stack().child(note(t!("inspector_candidates_explain")));
    for i in ReferenceWindow::page_range(0, count) {
        let id = graph.dependents[i];
        let slice = graph.dependent_target(i).map(|(_, slice)| slice);
        let item = reverse::readout(tab, scan, graph.frame, id, slice);
        let service = services.clone();
        let target = item.anchor;
        body = body.child(
            action_row(("inspect-dependent", i), item.hint)
                .px_1()
                .py_1()
                .flex_wrap()
                .justify_between()
                .child(location(tab, id))
                .child(note(item.label))
                .on_click(move |_, w, cx| {
                    service.dispatch(AppCommand::SelectAnchor(target), Some(w), cx)
                }),
        );
    }
    if count > ReferenceWindow::PAGE {
        body = body.child(note(t!(
            "inspector_candidates_more",
            count = ReferenceWindow::PAGE
        )));
    }
    Some(group().child(disclosure(
        "inspect-dependent-frames",
        t!("inspector_candidates"),
        t!("inspector_candidates_count", count = count),
        body,
    )))
}

fn reference_buffer(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
) -> impl IntoElement {
    let dpb = &graph.picture.dpb;
    let heading = t!(
        "ref_dpb",
        before = dpb.before.len(),
        after = dpb.after.len(),
        changes = dpb.marking
    )
    .into_owned();
    let chips = dpb.changes().map(|change| {
        let id = change.entry.frame;
        let (action, color) = match change.kind {
            DpbAction::Added => (t!("ref_added"), colors::audio()),
            DpbAction::Released => (t!("ref_released"), colors::warning()),
            DpbAction::Retained => (t!("ref_retained"), colors::text_secondary()),
            DpbAction::Remarked(_) => (t!("ref_changed"), colors::config()),
        };
        let button = Button::new(("dpb-frame", id.0 as usize))
            .xsmall()
            .outline()
            .label(change.to_string())
            .text_color(color)
            .tooltip(format!("{action} · {}", location(tab, id)));
        let target = analyzer_app::VideoPin::for_reference(&tab.session, id)
            .and_then(|pin| pin.analysis_key(&tab.session))
            .map_or(
                AppCommand::SelectAnchor(EntityAnchor::Frame(id)),
                AppCommand::SelectAnalysis,
            );
        jump(services, button, target)
    });
    let caption = t!(
        "ref_dpb_count",
        before = dpb.before.len(),
        after = dpb.after.len()
    )
    .into_owned();
    let tip = format!("{heading}\n{}", t!("ref_dpb_hint"));
    div()
        .id("reference-buffer")
        .w_full()
        .h(metrics().control + px(3.))
        .flex_none()
        .flex()
        .items_center()
        .whitespace_nowrap()
        .overflow_x_scroll()
        .gap_2()
        .border_t_1()
        .border_color(colors::border())
        .child(
            readout("reference-dpb", tip.clone())
                .flex_none()
                .child(caption)
                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx)),
        )
        .child(div().flex_none().flex().gap_1().children(chips))
        .child(
            div()
                .flex_none()
                .text_color(colors::text_secondary())
                .child(dpb.marking.to_string()),
        )
}

/// Restrict an observation to the exact scope shown in the graph.
/// In particular a measured zero vector is still a used reference.
fn source_node(
    tab: &SessionState,
    slot: ReferenceSlot,
    source: ReferenceSource,
    cell: Option<ReferenceProbe>,
    usage: Option<&ReferenceUsage>,
    pair: Option<ReferenceSlot>,
    can_pair: bool,
) -> diagram::Node {
    use diagram::{Action, Node};
    let title = format!("L{}[{}]", slot.list, slot.index);
    let id = match source {
        ReferenceSource::Coded(id) => id,
        ReferenceSource::Generated { poc } => {
            return Node {
                frame: None,
                title,
                proof: format!("POC {poc}"),
                hint: t!("ref_generated_hint", poc = poc).into(),
                action: Action::Generated,
                evidence: None,
                selected: false,
            };
        }
        ReferenceSource::Missing => {
            return Node {
                frame: None,
                title,
                proof: t!("ref_not_found").into(),
                hint: t!("ref_unmatched").into(),
                action: Action::Missing,
                evidence: None,
                selected: false,
            };
        }
    };
    let row = slot_readout(tab, usage, slot, id, can_pair);
    let (evidence, proof) = if tab.video_focus.graph == Some(ReferenceScope::Block)
        && ReferenceWindow::supports_probe(tab)
    {
        let observation = tab
            .video_producer()
            .and_then(|id| cell?.observation(tab.session.picture_references(id)?, slot));
        match observation {
            Some(SlotObservation::Grid(mv)) => {
                (
                    Evidence::Used,
                    t!("ref_motion", dx = mv.display_pixels()[0] : {:+}, dy = mv.display_pixels()[1] : {:+}).into_owned(),
                )
            }
            Some(SlotObservation::Spatial(mv)) => (
                Evidence::Used,
                t!("ref_motion", dx = format!("{:+}/16", mv.dx_16), dy = format!("{:+}/16", mv.dy_16)).into_owned(),
            ),
            Some(SlotObservation::Unused) => (Evidence::Unused, t!("ref_block_unused").into_owned()),
            None => (
                Evidence::Listed,
                if tab.video_focus.probe.is_none() {
                    t!("ref_pin")
                } else {
                    t!("ref_no_measurement")
                }
                .into_owned(),
            ),
        }
    } else {
        (row.evidence, row.label)
    };
    Node {
        frame: Some(id),
        title,
        hint: row.hint,
        proof,
        action: if can_pair {
            Action::Compare(slot)
        } else {
            Action::Unavailable
        },
        evidence: Some(evidence),
        selected: pair == Some(slot),
    }
}

fn evidence_note(
    store: &crate::stores::EngineStore,
    scope: ReferenceScope,
    window: &ReferenceWindow<'_>,
) -> String {
    let tab = store.active_tab();
    if window.graph.picture.skipped_rasl() {
        return t!("ref_rasl").into_owned();
    }
    if window.can_scan && store.scan_running() {
        return t!("ref_scanning").into_owned();
    }
    if let Some(error) = store
        .active_decode_state()
        .and_then(analyzer_decode::DecodeState::frame)
        .and_then(|frame| frame.block_error.as_ref())
    {
        return t!("ref_block_reason", frame = error.frame_id().0).into_owned();
    }
    if scope == ReferenceScope::Picture
        && !window.can_scan
        && store.active_reference_usage().is_none()
    {
        return t!("ref_candidates_only").into_owned();
    }
    match scope {
        ReferenceScope::Block => match tab.video_focus.probe {
            Some((x, y)) if !window.can_scan => format!("({x}, {y}) · {}", t!("video_cu_motion")),
            Some((x, y)) => t!("ref_pinned", x = x, y = y).into_owned(),
            None => t!("ref_pin_hint").into(),
        },
        ReferenceScope::Picture => {
            if let Some(pair) = store
                .active_pair()
                .filter(|p| p.comparison.reference().is_some())
                && let Some(usage) = store
                    .active_reference_usage()
                    .and_then(|u| u.target(pair.target))
            {
                return t!(
                    "ref_frame_coverage",
                    frame = pair.target.0,
                    coverage = percent(usage)
                )
                .into_owned();
            }
            if window.count(false) == 0 {
                return if window.graph.slice().is_none() {
                    t!("ref_select_slice")
                } else if !window.can_scan {
                    t!("ref_no_active_slots")
                } else {
                    t!("ref_no_slots")
                }
                .into_owned();
            }
            t!("ref_select_slot").into()
        }
        ReferenceScope::Gop => {
            if store.active_reference_scan().is_none() {
                t!("ref_scan_needed").into()
            } else {
                t!("ref_scanned").into()
            }
        }
    }
}

/// The stage sets this budget, independently of the chosen frame, scope,
/// number of references, decoded thumbnails or completion of a scan.
struct Deck {
    body: gpui::Pixels,
    stacked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrderTab {
    Hidden,
    Disabled,
    Available,
    Selected,
}

impl Deck {
    fn for_height(height: gpui::Pixels) -> Self {
        let small = metrics().small;
        let order = super::scan_lane::height();
        let diagram = px(42.) + small * 3.;
        let stacked = height >= small * 57.;
        let body = if stacked {
            diagram
                + order
                + px(4.)
                + if height >= small * 67. {
                    px(40.)
                } else {
                    px(0.)
                }
        } else if height >= small * 40. {
            diagram + px(54.)
        } else {
            order.max(diagram)
        };
        Self { body, stacked }
    }

    fn diagram_height(&self, has_order: bool) -> gpui::Pixels {
        if has_order && self.stacked {
            self.body - super::scan_lane::height() - px(4.)
        } else {
            self.body
        }
    }

    fn order_tab(&self, scope: ReferenceScope, has_order: bool, show_order: bool) -> OrderTab {
        if self.stacked || scope != ReferenceScope::Gop {
            OrderTab::Hidden
        } else if !has_order {
            OrderTab::Disabled
        } else if show_order {
            OrderTab::Selected
        } else {
            OrderTab::Available
        }
    }
}

pub(super) fn render_graph(
    services: &AppServices,
    tab: &SessionState,
    window: &ReferenceWindow<'_>,
    lane: Option<gpui::Div>,
    cx: &App,
) -> AnyElement {
    use diagram::{Action, Node};
    let store = services.engine.read(cx);
    let scope = window.scope(tab.video_focus.graph);
    let graph = &window.graph;
    let cell = super::paired::locked_reference(services, cx);
    let scan = store.active_reference_scan();
    let can_pair = matches!(
        store.active_decode_state(),
        Some(analyzer_decode::DecodeState::Ready(_))
    );
    let pair = store.active_pair().and_then(|p| p.comparison.reference());
    let usage = store.active_reference_usage();
    let mut nodes = Vec::with_capacity(1 + ReferenceWindow::PAGE * 2);
    for i in window.range(false) {
        let Some((slot, target)) = window.reference(i) else {
            continue;
        };
        nodes.push(source_node(tab, slot, target, cell, usage, pair, can_pair));
    }
    let center = nodes.len();
    nodes.push(Node {
        frame: Some(graph.frame),
        title: t!("ref_current").into(),
        proof: format!("POC {}", graph.picture.poc),
        hint: detail(window, usage.is_some()),
        action: Action::Current,
        evidence: None,
        selected: true,
    });
    for i in window.range(true) {
        let Some((id, slice)) = window.dependent(i) else {
            continue;
        };
        let value = reverse::readout(tab, scan, graph.frame, id, slice);
        nodes.push(Node {
            frame: Some(id),
            title: if value.evidence == Evidence::Used {
                t!("ref_use")
            } else {
                t!("ref_lists")
            }
            .into(),
            proof: value.label,
            hint: value.hint,
            action: Action::Open(value.anchor),
            evidence: Some(value.evidence),
            selected: false,
        });
    }
    let viewport = services.viewport.read(cx);
    let deck = Deck::for_height(viewport.stage_size.get().height);
    let order_tab = deck.order_tab(scope, lane.is_some(), window.view.show_order);
    let order_only = order_tab == OrderTab::Selected;
    let note = evidence_note(store, scope, window);
    // A complete slice measurement needs neither per-pixel navigation
    // nor the interactive GOP scan.
    let show_usage = scope == ReferenceScope::Block || window.can_scan || usage.is_some();
    let explanation = if show_usage {
        t!("ref_arrows", intro = note).into_owned()
    } else {
        note.clone()
    };
    let figure = div()
        .h(deck.body)
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(4.))
        .when(!order_only, |el| {
            el.child(diagram::row(
                services,
                tab,
                nodes,
                center,
                deck.diagram_height(lane.is_some()),
                cx,
            ))
        })
        .when(deck.stacked || order_only, |el| el.children(lane));
    let legend = readout("reference-legend", explanation.clone())
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .whitespace_nowrap()
        .text_color(colors::text_secondary())
        .when(show_usage, |el| {
            el.child(
                div()
                    .text_color(colors::accent())
                    .child(t!("ref_used_arrow")),
            )
        })
        .child(div().child(t!("ref_listed_arrow")))
        .tooltip(move |w, cx| Tooltip::new(explanation.clone()).build(w, cx));
    let status = div()
        .id("reference-scan-details")
        .w_full()
        .h(metrics().row + px(2.))
        .flex_none()
        .flex()
        .items_center()
        .overflow_x_scroll()
        .whitespace_nowrap()
        .gap_3()
        .child(legend)
        .when_some(scan, |el, data| {
            el.child(reverse::summary(
                services,
                graph,
                window.view,
                data,
                store.scan_running(),
            ))
        })
        .when(scan.is_none(), |el| {
            el.child(
                readout("reference-note", note.clone())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(colors::text_secondary())
                    .child(note.clone())
                    .tooltip(move |w, cx| Tooltip::new(note.clone()).build(w, cx)),
            )
        });
    div()
        .flex_none()
        .w_full()
        .bg(colors::deck())
        .border_b_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap(px(3.))
        .py_1()
        .px_2()
        .text_size(metrics().small)
        .child(strip::header(services, window, scope, order_tab, cx))
        .child(figure)
        .child(status)
        .child(reference_buffer(services, tab, graph))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_results_enable_order_without_replacing_the_graph() {
        let compact = Deck::for_height(metrics().small * 40.);
        let gop = ReferenceScope::Gop;
        assert_eq!(compact.order_tab(gop, false, false), OrderTab::Disabled);
        assert_eq!(compact.order_tab(gop, true, false), OrderTab::Available);
        assert_eq!(compact.order_tab(gop, true, true), OrderTab::Selected);
        assert_eq!(
            compact.order_tab(ReferenceScope::Picture, true, true),
            OrderTab::Hidden
        );
        let tall = Deck::for_height(metrics().small * 70.);
        assert_eq!(tall.order_tab(gop, true, true), OrderTab::Hidden);
    }

    #[test]
    fn scan_completion_never_displaces_the_video_or_clips_an_order_row() {
        for height in [350., 490., 550., 688., 800., 880., 1050.] {
            let deck = Deck::for_height(px(height));
            let rows = super::super::scan_lane::height();
            let after = deck.diagram_height(true);
            assert!(after >= px(42.) + metrics().small * 3.);
            if deck.stacked {
                assert_eq!(after + px(4.) + rows, deck.diagram_height(false));
            } else {
                assert!(rows <= deck.body);
                assert_eq!(after, deck.diagram_height(false));
            }
        }
    }

    #[test]
    fn a_listed_frame_without_verified_coverage_stays_unknown() {
        use analyzer_app::SessionId;
        use analyzer_inputs::demo;

        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        let addr = ReferenceSlot {
            slice: 1,
            list: 0,
            index: 2,
        };
        let slot = slot_readout(&tab, None, addr, FrameId(3), false);
        assert_eq!(slot.evidence, Evidence::Listed);
        assert_eq!(slot.label, "Listed · Unverified");
        assert!(slot.hint.contains("Actual coverage is unknown"));
        assert!(!slot.label.contains('%'));
        assert!(
            slot.hint
                .contains("Decode the current frame before comparing")
        );
        let node = source_node(
            &tab,
            addr,
            ReferenceSource::Coded(FrameId(3)),
            None,
            None,
            None,
            false,
        );
        assert!(matches!(node.action, diagram::Action::Unavailable));
        let paired = slot_readout(&tab, None, addr, FrameId(3), true);
        assert!(paired.hint.contains("L0[2] · Compare Frame #3"));
    }

    #[test]
    fn vvc_recovery_nodes_explain_generated_references_without_a_frame_link() {
        use analyzer_app::SessionId;
        use analyzer_inputs::{Inputs, ingest::elementary::assemblies};

        let bytes = include_bytes!("../../../../../codec/vvc/tests/vtm-gdr-p.vvc");
        let session = Inputs::from_bytes("cold.vvc", bytes.as_slice().into(), None).unwrap();
        let first = assemblies(&session).unwrap().frames()[0].record;
        let (tab, _) = SessionState::new(SessionId(1), "cold".into(), None, false, session);
        let refs = tab.session.picture_references(first).unwrap();
        let (slot, source) = ReferenceSlot::at_ordinal(0, &refs.slices[0], 0).unwrap();
        let node = source_node(&tab, slot, source, None, None, Some(slot), true);
        assert!(matches!(node.action, diagram::Action::Generated));
        assert_eq!(node.proof, "POC 4");
        assert!(node.hint.contains("8.3.4") && node.hint.contains("POC 4"));
        assert!(node.frame.is_none() && node.evidence.is_none() && !node.selected);
        let missing = source_node(
            &tab,
            slot,
            ReferenceSource::Missing,
            None,
            None,
            Some(slot),
            true,
        );
        assert!(matches!(missing.action, diagram::Action::Missing));
        assert_ne!(missing.proof, node.proof);
    }

    #[test]
    fn vvc_block_cards_keep_sixteenths_and_distinguish_unused_from_unknown() {
        use analyzer_app::{AnalysisView, WorkspaceEngine};
        use analyzer_playback::VideoSelection;
        let input = include_bytes!("../../../../../codec/vvc/tests/vtm-tmvp-sb-split.vvc");
        let session =
            analyzer_inputs::Inputs::from_bytes("split.vvc", input.as_slice().into(), None)
                .unwrap();
        let graph = session.presentation();
        let picture = &graph.pictures()[5];
        let from = graph.action(picture.producer).unwrap().record;
        let state = analyzer_decode::playback().video().decode_selection(
            &session,
            from,
            VideoSelection::Picture(picture.id),
            || false,
        );
        let map = state.frame().unwrap().blocks.as_ref().unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("split.vvc".into(), None, session)]);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Video,
            anchor: EntityAnchor::Frame(from),
        });
        engine.reduce(AppCommand::SetReferenceScope(Some(ReferenceScope::Block)));
        engine.active_tab_mut().video_focus.probe = Some((31, 0));
        let tab = engine.active_tab();
        let node = |list, point| {
            let slot = ReferenceSlot {
                slice: 0,
                list,
                index: 0,
            };
            let source = slot
                .source(tab.session.picture_references(from).unwrap())
                .unwrap();
            source_node(tab, slot, source, point, None, None, true)
        };
        let left = ReferenceProbe::at(map, 31, 0);
        assert_eq!(node(0, left).evidence, Some(Evidence::Unused));
        assert_eq!(node(1, left).proof, "Used (-24/16,+0/16)");
        assert_eq!(node(0, None).evidence, Some(Evidence::Listed));
        let right = ReferenceProbe::at(map, 32, 0);
        assert_eq!(node(0, right).proof, "Used (-144/16,+0/16)");
        assert_eq!(node(1, right).proof, "Used (-16/16,+0/16)");
    }

    #[test]
    fn hevc_card_uses_measured_motion_and_the_probe_survives_a_round_trip() {
        use analyzer_app::{AnalysisView, VideoComparison, WorkspaceEngine};
        use analyzer_core::ByteSource;
        use analyzer_decode::VideoDecoder;
        let input = include_bytes!("../../../../decode/tests/translation.h265").as_slice();
        let session = analyzer_inputs::Inputs::from_source(
            ByteSource::from_bytes("translation.h265", input.into()),
            analyzer_inputs::formats::HEVC_ANNEX_B,
        )
        .unwrap();
        let from = FrameId(5);
        let probe = (32, 32);
        let state = analyzer_decode::playback()
            .video()
            .decode_frame(&session, from);
        let map = state.frame().unwrap().blocks.as_ref().unwrap();
        let cell = ReferenceProbe::at(map, probe.0, probe.1).unwrap();
        let (mut engine, _) =
            WorkspaceEngine::new(vec![("translation.h265".into(), None, session)]);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Video,
            anchor: EntityAnchor::Frame(from),
        });
        assert_eq!(
            engine.active_tab().video_focus.graph,
            Some(ReferenceScope::Picture)
        );
        engine.reduce(AppCommand::SetReferenceScope(Some(ReferenceScope::Block)));
        engine.active_tab_mut().video_focus.probe = Some(probe);
        let used = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 1,
        };
        let source = |slot: ReferenceSlot, at| {
            let tab = engine.active_tab();
            let source = slot
                .source(tab.session.picture_references(from).unwrap())
                .unwrap();
            source_node(tab, slot, source, at, None, Some(used), true)
        };
        let idle = source(ReferenceSlot { index: 0, ..used }, Some(cell));
        assert_eq!(idle.frame, Some(FrameId(4)));
        assert_eq!(idle.evidence, Some(Evidence::Unused));
        assert!(!idle.selected);
        assert_eq!(idle.proof, "Unused by block");
        assert_eq!(source(used, None).proof, "No block measurement");
        let row = source(used, Some(cell));
        assert_eq!(row.frame, Some(FrameId(3)));
        assert_eq!(row.evidence, Some(Evidence::Used));
        assert!(row.selected);
        assert_eq!(row.proof, "Used (+0,+0)");
        let diagram::Action::Compare(slot) = row.action else {
            panic!("choosing a slot should only change the comparison")
        };
        engine.reduce(AppCommand::SetVideoComparison(Some(
            VideoComparison::Reference(slot),
        )));
        assert_eq!(engine.active_tab().selection.selected_frame, Some(from));
        let before = engine.active_tab().current_position();
        engine.reduce(AppCommand::FollowReference {
            from,
            slot,
            sample: Some(probe),
        });
        assert_eq!(engine.active_tab().selection.selected_frame, row.frame);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), before);
    }

    #[test]
    fn independent_slot_and_whole_picture_name_different_sample_sets() {
        let mut area = ReferenceCoverage {
            samples: ReferenceSamples::ColourPlane(2),
            used: 4,
            total: 4,
            used_cells: 1,
            total_cells: 1,
        };
        assert!(counts(area).contains("4 / 4 visible samples in plane 2"));
        area.samples = ReferenceSamples::AllColourPlanes;
        area.total = 12;
        area.total_cells = 3;
        assert!(counts(area).contains("4 / 12 visible samples across three planes"));
    }

    #[test]
    fn rounded_coverage_reserves_zero_and_full_for_exact_counts() {
        let label = |used| {
            percent(ReferenceCoverage {
                samples: ReferenceSamples::Luma,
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
        assert_eq!(fraction_label(0, 0, 2), "—");
        assert_eq!(fraction_label(1, 1_000_000, 2), "<0.01%");
        assert_eq!(fraction_label(999_999, 1_000_000, 2), ">99.99%");
        assert_eq!(fraction_label(3_182_336, 3_185_152, 2), "99.91%");
    }

    #[test]
    fn graph_pages_cover_each_slot_once_and_clamp_after_replay() {
        const PAGE: usize = ReferenceWindow::PAGE;
        let page_range = ReferenceWindow::page_range;
        for n in [0, 1, PAGE, PAGE + 1, PAGE * 3, 65] {
            let indices = (0..n.div_ceil(PAGE)).flat_map(|i| page_range(i, n));
            assert!(indices.eq(0..n));
        }
        assert_eq!(page_range(2, 0), 0..0);
        assert_eq!(page_range(3, PAGE + 1), PAGE..PAGE + 1);
    }
}
