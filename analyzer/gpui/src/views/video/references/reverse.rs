//! Reverse links use whole-picture coverage, independent of the selected slice.

use analyzer_app::{ReferenceGraph, SessionState, tr};
use analyzer_core::{EntityAnchor, FrameId, SubUnitId};
use analyzer_runtime::reference_scan::{MAX_PICTURES, ReferenceScan};
use gpui::{
    App, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement as _, Styled,
    div, prelude::FluentBuilder,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
};

use super::{counts, location, percent};
use crate::{
    design::colors,
    stores::{AppServices, viewport::ReferenceViewport},
};

pub(super) struct Readout {
    pub label: String,
    pub hint: String,
    pub used: bool,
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
    let mut label = String::from(tr!(ref_unmeasured));
    let mut hint = tr!(ref_open, location(tab, user));
    let mut used = false;
    if let Some(coverage) = edge.and_then(|e| e.coverage) {
        used = coverage.used > 0;
        label = if used {
            percent(coverage)
        } else {
            tr!(ref_unused_zero).into()
        };
        hint.push_str(&tr!(ref_usage, selected.0, counts(coverage)));
        if used && let Some(hits) = edge.and_then(|e| e.overlap) {
            label.push_str(&format!(" · ≈{hits} px"));
            hint.push_str(&tr!(ref_overlap, hits));
        }
    } else if let Some(scan) = scan {
        let status = scan
            .frame(user)
            .map_or(tr!(ref_outside), |row| super::scan_status(row.status));
        label = status.to_owned();
        hint.push_str(tr!(ref_candidate_hint));
    }
    let slice = edge.and_then(|e| e.slice).or(candidate_slice);
    if slice.is_some() {
        let verb = if used { tr!(ref_uses) } else { tr!(ref_lists) };
        hint.push_str(&tr!(ref_first_slice, verb, selected.0));
    }
    Readout {
        label,
        hint,
        used,
        anchor: slice.map_or(EntityAnchor::Frame(user), EntityAnchor::SubUnit),
    }
}

pub(super) fn controls(
    services: &AppServices,
    mut view: ReferenceViewport,
    cx: &App,
) -> impl IntoElement {
    let store = services.engine.read(cx);
    let engine = services.engine.clone();
    let row = div().flex().items_center().gap_1();
    if store.scan_running() {
        let stopping = store.scan_stopping();
        return row.child(
            Button::new("stop-gop-scan")
                .label(if stopping {
                    tr!(stopping)
                } else {
                    tr!(ref_stop)
                })
                .xsmall()
                .outline()
                .disabled(stopping)
                .tooltip(tr!(ref_stop_hint))
                .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.stop_scan(cx))),
        );
    }
    let region = store.scan_cell(services.viewport.read(cx).video.locked);
    let mut hint = tr!(ref_scan_hint, MAX_PICTURES);
    if let Some(cell) = region {
        hint.push_str(&tr!(
            ref_estimate,
            cell.width,
            cell.height,
            cell.x,
            cell.y,
            view.frame.0
        ));
    }
    let viewport = services.viewport.clone();
    let svc = services.clone();
    let ready = store.active_reference_scan().is_some();
    view.pages[1] = 0;
    view.show_all_candidates = false;
    row.child(
        Button::new("start-gop-scan")
            .label(if ready {
                tr!(ref_rescan)
            } else {
                tr!(ref_scan)
            })
            .xsmall()
            .outline()
            .tooltip(hint)
            .on_click(move |_, window, cx| {
                svc.dispatch(
                    analyzer_app::AppCommand::SetReferenceScope(Some(
                        analyzer_app::ReferenceScope::Gop,
                    )),
                    Some(window),
                    cx,
                );
                viewport.update(cx, |vp, cx| {
                    vp.video.reference_graph = Some(view);
                    cx.notify();
                });
                engine.update(cx, |store, cx| store.scan_gop(view.frame, region, cx));
            }),
    )
    .when(ready, |row| {
        let engine = services.engine.clone();
        row.child(
            Button::new("clear-gop-scan")
                .label(tr!(audio_clear))
                .xsmall()
                .ghost()
                .tooltip(tr!(ref_clear))
                .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.clear_scan(cx))),
        )
    })
}

fn extent(scan: &ReferenceScan) -> String {
    let mut label = match (scan.frames.first(), scan.frames.last()) {
        (Some(first), Some(last)) => tr!(ref_range, first.id.0, last.id.0),
        _ => tr!(ref_empty).into(),
    };
    let verified = scan
        .frames
        .iter()
        .filter(|row| row.status.is_verified())
        .count();
    label.push_str(&tr!(ref_verified_count, verified, scan.frames.len()));
    if scan.cancelled {
        label.push_str(tr!(ref_stopped));
    }
    if scan.truncated {
        label.push_str(tr!(ref_limited));
    }
    if let Some(cell) = scan.region {
        label.push_str(&tr!(
            ref_cell,
            scan.anchor.0,
            cell.x,
            cell.y,
            cell.width,
            cell.height
        ));
    }
    label
}

pub(super) fn summary(
    services: &AppServices,
    graph: &ReferenceGraph<'_>,
    view: ReferenceViewport,
    scan: &ReferenceScan,
) -> impl IntoElement {
    let label = extent(scan);
    let partial =
        scan.cancelled || scan.truncated || scan.frames.iter().any(|f| !f.status.is_verified());
    let mut hint = tr!(ref_scope, label);
    if scan.region.is_some() {
        hint.push_str(tr!(ref_overlap_hint));
    }
    let mut row = div().w_full().flex().items_center().gap_1().child(
        div()
            .id("scan-extent")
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
        (false, tr!(ref_uses), scan.users(graph.frame).len()),
        (true, tr!(ref_all), graph.dependents.len()),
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
                tr!(ref_all_hint)
            } else {
                tr!(ref_verified_hint)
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
    use analyzer_core::{AnalysisSession, ByteSource, InputFormat};
    use analyzer_decode::BlockRect;
    use analyzer_runtime::reference_scan::scan_references;

    use super::*;

    #[test]
    fn reverse_links_distinguish_used_unused_and_unscanned_candidates() {
        let bytes = include_bytes!("../../../../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("translation.h265", bytes.as_slice().into());
        let session = AnalysisSession::from_source(source, InputFormat::AnnexBHevc).unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "test".into(), None, false, session);
        let cell = BlockRect {
            x: 32,
            y: 32,
            width: 4,
            height: 4,
        };
        let user = FrameId(5);
        let slice = tab.session.picture_references(user).unwrap().slices[0].sub_unit_id;
        let scan = scan_references(&tab.session, FrameId(3), Some(cell), || false);
        let direct = readout(&tab, Some(&scan), FrameId(3), user, None);
        assert!(direct.used && direct.label.contains("100% · ≈16 px"));
        assert!(direct.hint.contains("估计重叠"));
        assert!(direct.hint.contains("256 / 256 个 4×4 单元"));
        assert!(direct.hint.contains("4096 / 4096 可见亮度样本"));
        assert_eq!(direct.anchor, EntityAnchor::SubUnit(slice));

        let unused = readout(&tab, Some(&scan), FrameId(4), user, Some(slice));
        assert!(!unused.used && unused.label.ends_with(" · 0%"));
        assert_eq!(unused.anchor, EntityAnchor::SubUnit(slice));
        assert!(unused.hint.contains("0 / 256 个 4×4 单元"));

        let stopped = scan_references(&tab.session, FrameId(3), None, || true);
        let unknown = readout(&tab, Some(&stopped), FrameId(4), user, Some(slice));
        assert!(!unknown.used && unknown.label.ends_with("未扫描"));
        assert!(!unknown.label.contains('%'));
        assert!(extent(&stopped).contains("0/3 已核实 · 已停止"));
    }
}
