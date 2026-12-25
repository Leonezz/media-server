//! Reverse links use whole-picture coverage, independent of the selected slice.

use analyzer_app::{ReferenceGraph, SessionState};
use analyzer_core::{EntityAnchor, FrameId, SubUnitId};
use analyzer_runtime::reference_scan::{MAX_PICTURES, ReferenceScan};
use gpui::{App, IntoElement, ParentElement, StatefulInteractiveElement as _, Styled, div};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
};
use rust_i18n::t;

use super::{Evidence, counts, location, percent};
use crate::{
    design::{colors, metrics},
    stores::{AppServices, viewport::ReferenceViewport},
};

pub(super) struct Readout {
    pub label: String,
    pub hint: String,
    pub evidence: Evidence,
    pub anchor: EntityAnchor,
}

pub(super) fn readout(
    tab: &SessionState,
    scan: Option<&ReferenceScan>,
    selected: FrameId,
    user: FrameId,
    candidate_slice: Option<SubUnitId>,
) -> Readout {
    let edge = scan.and_then(|s| s.edge(user, selected));
    let mut label = String::from(t!("ref_unmeasured"));
    let mut hint = t!("ref_open", target = location(tab, user)).into_owned();
    let mut evidence = Evidence::Listed;
    if let Some(coverage) = edge.and_then(|e| e.coverage) {
        let used = coverage.used > 0;
        evidence = Evidence::measured(used);
        label = if used {
            percent(coverage)
        } else {
            t!("ref_unused_zero").into()
        };
        hint.push_str(&t!(
            "ref_usage",
            frame = selected.0,
            coverage = counts(coverage)
        ));
        if used && let Some(hits) = edge.and_then(|e| e.overlap) {
            if coverage.samples == analyzer_app::ReferenceSamples::AllColourPlanes {
                label.push_str(&t!("ref_overlap_planes", count = hits));
            } else {
                label.push_str(&format!(" · ≈{hits} px"));
            }
            hint.push_str(&t!("ref_overlap", count = hits));
        }
    } else {
        let row = scan.and_then(|s| s.frame(user));
        if scan.is_some() {
            let status = row.map_or(t!("ref_outside"), |row| super::scan_status(row.status));
            hint.push_str(&format!(" · {status}"));
            label = status.into_owned();
        }
        hint.push_str(&t!("ref_candidate_hint"));
        if row.is_some_and(|row| {
            row.status == analyzer_runtime::reference_scan::ScanStatus::Unavailable
        }) {
            hint.push_str(&t!("ref_unavailable_hint"));
        }
    }
    let slice = edge.and_then(|e| e.slice).or(candidate_slice);
    if slice.is_some() {
        let verb = if evidence == Evidence::Used {
            t!("ref_uses")
        } else {
            t!("ref_lists")
        };
        hint.push_str(&t!("ref_first_slice", action = verb, frame = selected.0));
    }
    Readout {
        label,
        hint,
        evidence,
        anchor: slice.map_or(EntityAnchor::Frame(user), EntityAnchor::SubUnit),
    }
}

pub(super) fn controls(
    services: &AppServices,
    view: ReferenceViewport,
    cx: &App,
) -> impl IntoElement {
    let store = services.engine.read(cx);
    let engine = services.engine.clone();
    // Keep the same action under the pointer when a scan finishes.
    let ready = store.active_reference_scan().is_some();
    let clear = services.engine.clone();
    let row = |action: Button| {
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .child(action.xsmall().outline().w(metrics().small * 9.5))
            .child(
                Button::new("clear-gop-scan")
                    .label(t!("audio_clear"))
                    .xsmall()
                    .ghost()
                    .disabled(!ready)
                    .tooltip(t!("ref_clear"))
                    .on_click(move |_, _, cx| clear.update(cx, |store, cx| store.clear_scan(cx))),
            )
    };
    if store.scan_running() {
        let stopping = store.scan_stopping();
        return row(Button::new("stop-gop-scan")
            .label(if stopping {
                t!("stopping")
            } else {
                t!("ref_stop")
            })
            .disabled(stopping)
            .tooltip(t!("ref_stop_hint"))
            .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.stop_scan(cx))));
    }
    let region = store.scan_cell(services.viewport.read(cx).video.locked);
    let mut hint = t!("ref_scan_hint", limit = MAX_PICTURES).into_owned();
    if let Some(cell) = region {
        hint.push_str(&t!(
            "ref_estimate",
            width = cell.width,
            height = cell.height,
            x = cell.x,
            y = cell.y,
            frame = view.frame.0
        ));
    }
    let svc = services.clone();
    row(Button::new("start-gop-scan")
        .label(if ready {
            t!("ref_rescan")
        } else {
            t!("ref_scan")
        })
        .tooltip(hint)
        .on_click(move |_, window, cx| {
            svc.dispatch(
                analyzer_app::AppCommand::SetReferenceScope(Some(
                    analyzer_app::ReferenceScope::Gop,
                )),
                Some(window),
                cx,
            );
            engine.update(cx, |store, cx| store.scan_gop(view.frame, region, cx));
        }))
}

pub(crate) fn extent(scan: &ReferenceScan, refreshing: bool) -> String {
    let mut label = match (scan.frames.first(), scan.frames.last()) {
        (Some(first), Some(last)) => {
            t!("ref_range", first = first.id.0, last = last.id.0).into_owned()
        }
        _ => t!("ref_empty").into(),
    };
    let verified = scan
        .frames
        .iter()
        .filter(|row| row.status.is_verified())
        .count();
    label.push_str(&t!(
        "ref_verified_count",
        verified = verified,
        total = scan.frames.len()
    ));
    if scan.cancelled {
        label.push_str(&t!("ref_stopped"));
    }
    if scan.truncated {
        label.push_str(&t!("ref_limited"));
    }
    if let Some(cell) = scan.region {
        label.push_str(&t!(
            "ref_cell",
            frame = scan.anchor.0,
            x = cell.x,
            y = cell.y,
            width = cell.width,
            height = cell.height
        ));
    }
    if refreshing {
        t!("ref_refreshing", result = label).into_owned()
    } else {
        label
    }
}

pub(super) fn summary(
    services: &AppServices,
    graph: &ReferenceGraph<'_>,
    view: ReferenceViewport,
    scan: &ReferenceScan,
    refreshing: bool,
) -> impl IntoElement {
    let label = extent(scan, refreshing);
    let partial =
        scan.cancelled || scan.truncated || scan.frames.iter().any(|f| !f.status.is_verified());
    let mut hint = t!("ref_scope", scope = label).into_owned();
    if scan.region.is_some() {
        hint.push_str(&t!("ref_overlap_hint"));
    }
    let mut row = div()
        .flex_1()
        .min_w(gpui::px(322.))
        .flex()
        .items_center()
        .gap_1()
        .child(
            crate::components::readout("scan-extent", label.clone())
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(if partial {
                    colors::warning()
                } else {
                    colors::text_secondary()
                })
                .child(label)
                .tooltip(move |w, cx| Tooltip::new(hint.clone()).build(w, cx)),
        );
    for (all, title, count) in [
        (false, t!("ref_confirmed"), scan.users(graph.frame).len()),
        (true, t!("ref_all"), graph.dependents.len()),
    ] {
        let viewport = services.viewport.clone();
        let active = view.show_all_candidates == all;
        let mut next = view;
        next.show_all_candidates = all;
        next.pages[1] = 0;
        let button = Button::new(("reverse-links", usize::from(all)))
            .xsmall()
            .label(format!("{title} · {count}"))
            .selected(active)
            .tooltip(if all {
                t!("ref_all_hint")
            } else {
                t!("ref_verified_hint")
            })
            .on_click(move |_, _, cx| {
                viewport.update(cx, |vp, cx| {
                    vp.video.reference_graph = Some(next);
                    cx.notify();
                })
            });
        row = row.child(if active {
            button.primary()
        } else {
            button.outline()
        });
    }
    row
}

#[cfg(test)]
mod tests {
    use analyzer_app::SessionId;
    use analyzer_core::ByteSource;
    use analyzer_decode::BlockRect;
    use analyzer_runtime::reference_scan::scan_references;

    use super::*;

    #[test]
    fn reverse_links_distinguish_used_unused_and_unscanned_candidates() {
        let bytes = include_bytes!("../../../../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("translation.h265", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "test".into(), None, false, session);
        let cell = BlockRect {
            x: 32,
            y: 32,
            width: 4,
            height: 4,
        };
        let user = FrameId(5);
        let slice = tab.session.picture_references(user).unwrap().slices[0].sub_unit_id;
        let listed = readout(&tab, None, FrameId(3), user, Some(slice));
        assert_eq!(listed.evidence, Evidence::Listed);
        assert!(listed.hint.contains("L0 or L1"));
        assert!(!listed.label.contains('%'));
        let scan = scan_references(
            crate::playback(),
            &tab.session,
            FrameId(3),
            Some(cell),
            || false,
        );
        let direct = readout(&tab, Some(&scan), FrameId(3), user, None);
        assert_eq!(direct.evidence, Evidence::Used);
        assert!(direct.label.contains("100% · ≈16 px"));
        assert!(direct.hint.contains("Estimated overlap"));
        assert!(direct.hint.contains("256 / 256 4×4 cells"));
        assert!(direct.hint.contains("4096 / 4096 visible luma samples"));
        assert_eq!(direct.anchor, EntityAnchor::SubUnit(slice));

        let unused = readout(&tab, Some(&scan), FrameId(4), user, Some(slice));
        assert_eq!(unused.evidence, Evidence::Unused);
        assert!(unused.label.ends_with(" · 0%"));
        assert_eq!(unused.anchor, EntityAnchor::SubUnit(slice));
        assert!(unused.hint.contains("0 / 256 4×4 cells"));

        let stopped = scan_references(crate::playback(), &tab.session, FrameId(3), None, || true);
        let unknown = readout(&tab, Some(&stopped), FrameId(4), user, Some(slice));
        assert_eq!(unknown.evidence, Evidence::Listed);
        assert!(unknown.label.ends_with("Unscanned"));
        assert!(!unknown.label.contains('%'));
        assert!(extent(&stopped, false).contains("0/3 verified · Stopped"));
        assert!(extent(&stopped, true).starts_with("Rescanning · Previous result"));
    }
}
