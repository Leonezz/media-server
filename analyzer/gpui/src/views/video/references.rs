//! One hop in decoding order. The left lane is slot-accurate, including
//! repeats and holes. The right lane lists each dependent picture once.

mod diagram;
mod reverse;
mod strip;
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
use gpui_kit::component::{Disableable as _, Sizable as _, button::Button, tooltip::Tooltip};
pub(super) use strip::controls;

use crate::{
    components::readout,
    design::{colors, metrics},
    stores::{AppServices, engine_store::ReferenceWindow},
};

pub(super) fn scan_status(status: analyzer_runtime::reference_scan::ScanStatus) -> &'static str {
    use analyzer_runtime::reference_scan::ScanStatus::*;
    match status {
        Unscanned => "未扫描",
        Verified => "已核实",
        NoReferences => "无参考",
        MissingReferences => "参考缺失",
        Damaged => "损坏",
        Unavailable => "无法测量",
        ReplayLimit => "重放受限",
    }
}

fn detail(graph: &ReferenceGraph<'_>) -> String {
    let mut text = graph.summary();
    if let Some(rps) = graph.picture.rps_summary() {
        text.push('\n');
        text.push_str(&rps);
    }
    text.push_str("\nL0 和 L1 列出候选帧。百分比表示该槽位覆盖的可见切片面积。\n两张表可以覆盖同一位置。锁定像素后切换到所选块可核实实际使用。");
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
        "{} / {} 可见亮度样本 · {} / {} 个 4×4 单元",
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
    let action = if paired {
        "对照"
    } else {
        "需先解码当前帧才能对照"
    };
    let mut hint = format!("L{list}[{index}] · {action} {}", location(tab, id));
    let Some(coverage) = usage.and_then(|u| u.slot(slice, list, index)) else {
        hint.push_str("\n候选帧 · 当前切片尚无覆盖测量。");
        return SlotReadout {
            label: "候选 · 未测".into(),
            hint,
            used: false,
        };
    };
    let label = format!(
        "{} {}",
        if coverage.used == 0 {
            "已测未用"
        } else {
            "使用"
        },
        percent(coverage)
    );
    let status = if coverage.used == 0 {
        "该槽位未用"
    } else {
        "已使用"
    };
    hint.push_str(&format!("\n{status} · 所选切片 · {}", counts(coverage)));
    if let Some(frame) = usage.and_then(|u| u.target(id)) {
        hint.push_str(&format!(
            "\n整帧 · {} · {} 所有槽位去重",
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
    let mut text = format!("帧 #{}", id.0);
    if let Some(picture) = tab.session.picture_references(id) {
        text.push_str(&format!(" · POC {}", picture.poc));
    }
    if !tab.frame_visible(id) {
        text.push_str(" · 已被当前筛选条件隐藏");
    }
    text
}

fn jump(services: &AppServices, button: Button, target: EntityAnchor) -> Button {
    let services = services.clone();
    button.on_click(move |_, window, cx| {
        services.dispatch(AppCommand::SelectAnchor(target), Some(window), cx);
    })
}

fn reference_buffer(
    services: &AppServices,
    tab: &SessionState,
    graph: &ReferenceGraph<'_>,
) -> impl IntoElement {
    let dpb = &graph.picture.dpb;
    let heading = format!(
        "参考帧缓冲 DPB  {} → {}  ·  {}",
        dpb.before.len(),
        dpb.after.len(),
        dpb.marking
    );
    let chips = dpb.changes().map(|change| {
        let id = change.entry.frame;
        let (action, color) = match change.kind {
            DpbAction::Added => ("加入", colors::audio()),
            DpbAction::Released => ("释放", colors::warning()),
            DpbAction::Retained => ("保留", colors::text_secondary()),
            DpbAction::Remarked(_) => ("标记变更", colors::config()),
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
            Tooltip::new("参考标记前后的解码图像缓冲。+ 加入，− 释放，ST 短期，LT 长期。AVC 显示 FrameNum 或 LongTermFrameIdx。保留不代表已使用。").build(w, cx)
        }))
        .child(div().flex().flex_wrap().gap_1().children(chips))
}

/// Restrict an observation to the exact scope shown in the graph.
/// In particular a measured zero vector is still a used reference.
fn source_node(
    tab: &SessionState,
    slot: ReferenceSlot,
    target: Option<FrameId>,
    cell: Option<analyzer_core::model::PredictionCell>,
    usage: Option<&ReferenceUsage>,
    pair: Option<ReferenceSlot>,
    can_pair: bool,
) -> diagram::Node {
    use diagram::{Action, Node};
    let title = format!("L{}[{}]", slot.list, slot.index);
    let Some(id) = target else {
        return Node {
            frame: None,
            title,
            proof: "未找到来源".into(),
            hint: "该参考槽在当前解码链中没有匹配画面".into(),
            action: Action::Missing,
            used: false,
            selected: false,
        };
    };
    let row = slot_readout(tab, usage, slot, id, can_pair);
    let (used, proof) = if tab.video_focus.graph == Some(ReferenceScope::Block) {
        match slot.observed(cell) {
            Some(true) => {
                let mv = cell
                    .and_then(|c| slot.motion(c))
                    .expect("observed slots have a vector");
                (
                    true,
                    format!(
                        "使用 ({:+},{:+})",
                        f32::from(mv.dx) / 4.,
                        f32::from(mv.dy) / 4.
                    ),
                )
            }
            Some(false) => (false, "该块未用".to_owned()),
            None => (
                false,
                if tab.video_focus.probe.is_none() {
                    "待锁定像素"
                } else {
                    "块无测量"
                }
                .to_owned(),
            ),
        }
    } else {
        (row.used, row.label)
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
        used,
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
        return "随机访问时跳过 RASL，部分候选可能在采集区间之前。".to_owned();
    }
    if store.scan_running() {
        return "正在核实后续使用者。停止后保留已完成的测量。".to_owned();
    }
    match scope {
        ReferenceScope::Block => match tab.video_focus.probe {
            Some((x, y)) => {
                format!("({x}, {y}) · 位移单位为像素，零位移也可能实际使用 · 右侧按整帧统计")
            }
            None => "点击画面锁定像素，再查看该块用到的 L0、L1 与位移。".into(),
        },
        ReferenceScope::Picture => {
            if let Some(pair) = store
                .active_pair()
                .filter(|p| p.comparison.reference().is_some())
                && let Some(usage) = store
                    .active_reference_usage()
                    .and_then(|u| u.target(pair.target))
            {
                return format!(
                    "来源 #{} 覆盖整帧 {} · 槽位按切片统计，双向预测的覆盖可能重叠",
                    pair.target.0,
                    percent(usage)
                );
            }
            if window.count(false) == 0 {
                return if window.graph.slice().is_none() {
                    "选择一个切片检查参考列表。"
                } else {
                    "当前切片没有活动参考槽。扫描 GOP 可核实后续使用者。"
                }
                .to_owned();
            }
            "选择左侧槽位对照画面 · 百分比按当前切片的可见亮度样本计算，双向预测可重叠".into()
        }
        ReferenceScope::Gop => {
            if store.active_reference_scan().is_none() {
                "扫描后可核实使用者。未扫描区间无法判断是否使用。".into()
            } else {
                "使用者仅覆盖已扫描区间 · ≈ 表示落入扫描时所选单元的样本估计值".into()
            }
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
    let scope = tab.video_focus.graph.unwrap_or(ReferenceScope::Picture);
    let graph = &window.graph;
    let cell = super::paired::locked_cell(services, cx);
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
        title: "当前".into(),
        proof: format!("POC {}", graph.picture.poc),
        hint: detail(graph),
        action: Action::Current,
        used: false,
        selected: true,
    });
    for i in window.range(true) {
        let Some((id, slice)) = window.dependent(i) else {
            continue;
        };
        let value = reverse::readout(tab, scan, graph.frame, id, slice);
        nodes.push(Node {
            frame: Some(id),
            title: if value.used { "使用" } else { "列出" }.into(),
            proof: value.label,
            hint: value.hint,
            action: Action::Open(value.anchor),
            used: value.used,
            selected: false,
        });
    }
    let height = services.viewport.read(cx).stage_size.get().height;
    let compact = height < metrics().row * 15.;
    let note = evidence_note(store, scope, window);
    let explanation =
        format!("{note}\n实线箭头从来源指向使用帧。虚线只说明在列表中，不能据此确定使用。");
    let mut area = div()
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
        .child(strip::header(services, window, scope, cx))
        .child(diagram::row(services, tab, nodes, center, compact, cx))
        .child(
            readout("reference-legend", explanation.clone())
                .flex()
                .items_center()
                .gap_2()
                .w_full()
                .whitespace_nowrap()
                .text_color(colors::text_secondary())
                .child(
                    div()
                        .flex_none()
                        .text_color(colors::accent())
                        .child("→ 已证实使用"),
                )
                .child(div().flex_none().child("┄ 仅列出"))
                .child(div().flex_1().min_w_0().truncate().child(note))
                .tooltip(move |w, cx| Tooltip::new(explanation.clone()).build(w, cx)),
        );
    if scope == ReferenceScope::Gop {
        area = area.child(
            div()
                .id("reference-scan-details")
                .flex_none()
                .w_full()
                .max_h((height * 0.25).clamp(px(70.), px(230.)))
                .overflow_y_scroll()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .when_some(scan, |el, data| {
                            el.child(reverse::summary(services, graph, window.view, data))
                        })
                        .children(lane)
                        .child(reference_buffer(services, tab, graph)),
                ),
        );
    }
    area.into_any_element()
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
        assert_eq!(slot.label, "候选 · 未测");
        assert!(slot.hint.contains("需先解码当前帧才能对照"));
        let node = source_node(&tab, addr, Some(FrameId(3)), None, None, None, false);
        assert!(matches!(node.action, diagram::Action::Unavailable));
        let paired = slot_readout(&tab, None, addr, FrameId(3), true);
        assert!(paired.hint.contains("L0[2] · 对照 帧 #3"));
    }

    #[test]
    fn hevc_card_uses_measured_motion_and_the_probe_survives_a_round_trip() {
        use analyzer_app::{AnalysisView, VideoComparison, WorkspaceEngine};
        use analyzer_core::{AnalysisSession, ByteSource, InputFormat};
        use analyzer_decode::{HybridVideoDecoder, VideoDecoder};
        let input = include_bytes!("../../../../decode/tests/translation.h265").as_slice();
        let session = AnalysisSession::from_source(
            ByteSource::from_bytes("translation.h265", input.into()),
            InputFormat::AnnexBHevc,
        )
        .unwrap();
        let from = FrameId(5);
        let probe = (32, 32);
        let state = HybridVideoDecoder::new().decode_frame(&session, from);
        let map = state.frame().unwrap().blocks.as_ref().unwrap();
        let cell = map.prediction_at(probe.0, probe.1).unwrap();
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
            let target = slot.target(tab.session.picture_references(from).unwrap());
            source_node(tab, slot, target, at, None, Some(used), true)
        };
        let idle = source(ReferenceSlot { index: 0, ..used }, Some(cell));
        assert_eq!(idle.frame, Some(FrameId(4)));
        assert!(!idle.used && !idle.selected);
        assert_eq!(idle.proof, "该块未用");
        assert_eq!(source(used, None).proof, "块无测量");
        let row = source(used, Some(cell));
        assert_eq!(row.frame, Some(FrameId(3)));
        assert!(row.used && row.selected);
        assert_eq!(row.proof, "使用 (+0,+0)");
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
