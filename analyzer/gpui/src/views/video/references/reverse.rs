//! Reverse links use whole-picture coverage, independent of the selected slice.

use analyzer_app::{ReferenceGraph, SessionState};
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
    let mut label = String::from("候选 · 未测");
    let mut hint = format!("打开 {}", location(tab, user));
    let mut used = false;
    if let Some(coverage) = edge.and_then(|e| e.coverage) {
        used = coverage.used > 0;
        label = if used {
            percent(coverage)
        } else {
            "已测未用 · 0%".into()
        };
        hint.push_str(&format!(
            "\n对 #{} 的使用 · 所有切片及列表去重 · {}",
            selected.0,
            counts(coverage)
        ));
        if used && let Some(hits) = edge.and_then(|e| e.overlap) {
            label.push_str(&format!(" · ≈{hits} px"));
            hint.push_str(&format!(
                "\n估计重叠 · {hits} 个预测样本投影到扫描单元。仅计样本中心，不含插值抽头。"
            ));
        }
    } else if let Some(scan) = scan {
        let status = scan
            .frame(user)
            .map_or("扫描范围外", |row| super::scan_status(row.status));
        label = status.to_owned();
        hint.push_str("\n仅列为候选，尚未确认使用。");
    }
    let slice = edge.and_then(|e| e.slice).or(candidate_slice);
    if slice.is_some() {
        let verb = if used { "实际使用" } else { "列出" };
        hint.push_str(&format!("\n打开首个{verb} #{} 的切片。", selected.0));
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
                    "正在停止…"
                } else {
                    "停止扫描"
                })
                .xsmall()
                .outline()
                .disabled(stopping)
                .tooltip("保留已完成的测量，其余帧标记为未扫描")
                .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.stop_scan(cx))),
        );
    }
    let region = store.scan_cell(services.viewport.read(cx).video.locked);
    let mut hint =
        format!("核实哪些后续帧实际使用了当前帧。最多扫描 {MAX_PICTURES} 帧，可能包含下个 GOP。");
    if let Some(cell) = region {
        hint.push_str(&format!(
            "\n估算落入 {}×{} 单元的样本数，位置 ({}, {})，帧 #{}。",
            cell.width, cell.height, cell.x, cell.y, view.frame.0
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
                "从此处重扫"
            } else {
                "扫描 GOP"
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
                .label("清除")
                .xsmall()
                .ghost()
                .tooltip("清除扫描结果并恢复原时间轴")
                .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.clear_scan(cx))),
        )
    })
}

fn extent(scan: &ReferenceScan) -> String {
    let mut label = match (scan.frames.first(), scan.frames.last()) {
        (Some(first), Some(last)) => format!("扫描 #{}–#{}", first.id.0, last.id.0),
        _ => "空扫描".into(),
    };
    let verified = scan
        .frames
        .iter()
        .filter(|row| row.status.is_verified())
        .count();
    label.push_str(&format!(" · {verified}/{} 已核实", scan.frames.len()));
    if scan.cancelled {
        label.push_str(" · 已停止");
    }
    if scan.truncated {
        label.push_str(" · 达到上限");
    }
    if let Some(cell) = scan.region {
        label.push_str(&format!(
            " · #{} 单元 ({}, {}) {}×{}",
            scan.anchor.0, cell.x, cell.y, cell.width, cell.height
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
    let mut hint = format!("{label}\n实际使用者仅覆盖扫描范围，候选包含全部已索引记录。");
    if scan.region.is_some() {
        hint.push_str("\n≈ 表示与启动扫描时锁定单元的估计重叠。");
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
        (false, "实际使用", scan.users(graph.frame).len()),
        (true, "全部候选", graph.dependents.len()),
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
                "列出该候选的全部帧，包含未扫描的画面"
            } else {
                "仅查看本次扫描确认实际使用的帧"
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
