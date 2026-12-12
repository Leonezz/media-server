pub mod audio;
pub mod config;
pub mod flow;
pub mod signaling;
pub mod telemetry;
pub mod video;

pub use audio::AudioStagePresenter;
pub use config::ConfigStagePresenter;
pub use flow::FlowStagePresenter;
pub use signaling::SignalingStagePresenter;
pub use telemetry::TelemetryStagePresenter;
pub use video::VideoStagePresenter;

use analyzer_app::AppCommand;
use analyzer_core::{DiagnosticSeverity, EntityAnchor, SummaryRow, SummarySection};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::theme::ActiveTheme as _;
use wire_codec::SyntaxValue;

use crate::{components::StatusBadge, stores::AppServices, theme::colors};

/// Dense 2-column engineering key-value table for Stage summary sections.
pub(super) fn render_summary_section(sec: &SummarySection, cx: &App) -> impl IntoElement {
    let mono_font = cx.theme().mono_font_family.clone();
    let pairs: Vec<(String, String)> = sec
        .rows
        .iter()
        .map(|r| (r.key.clone(), r.value.clone()))
        .collect();
    let use_two_cols = pairs.len() >= 4;

    let render_pair = |key: String, val: String| {
        div()
            .w_full()
            .py(px(3.))
            .border_b_1()
            .border_color(colors::bg_elevated())
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .text_xs()
            .child(div().text_color(colors::text_muted()).child(key))
            .child(
                div()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_primary())
                    .child(val),
            )
    };

    let grid = if use_two_cols {
        let mid = pairs.len().div_ceil(2);
        let (left, right) = pairs.split_at(mid);
        div()
            .w_full()
            .flex()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .children(left.iter().cloned().map(|(k, v)| render_pair(k, v))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .children(right.iter().cloned().map(|(k, v)| render_pair(k, v))),
            )
            .into_any_element()
    } else {
        div()
            .w_full()
            .flex()
            .flex_col()
            .children(pairs.into_iter().map(|(k, v)| render_pair(k, v)))
            .into_any_element()
    };

    div()
        .p_3()
        .rounded_md()
        .bg(colors::bg_panel())
        .border_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(colors::text_secondary())
                .child(sec.title.clone()),
        )
        .child(grid)
}

/// Extract up to 12 informative leaf wire fields from the active tab's `InspectView`
/// and present them as a dense `SummarySection` card in Zone 3 Stage.
pub(super) fn render_syntax_highlights(services: &AppServices, cx: &App) -> Option<AnyElement> {
    let tab = services.engine.read(cx).active_tab();
    let view = tab.inspect_view.as_ref()?;
    let mut rows: Vec<SummaryRow> = Vec::new();

    for nid in view.tree.preorder_ids() {
        if rows.len() >= 12 {
            break;
        }
        let Some(node) = view.tree.get(nid) else {
            continue;
        };
        let node_name = node.name();
        if node_name.is_empty() || node_name.starts_with("reserved") || node_name == "padding" {
            continue;
        }
        if matches!(
            node.value,
            SyntaxValue::Bool(_)
                | SyntaxValue::UInt(_)
                | SyntaxValue::Int(_)
                | SyntaxValue::Float(_)
                | SyntaxValue::Text(_)
        ) {
            let val = node.formatted_value();
            let formatted = match &node.meaning {
                Some(m) => format!("{val} ({m})"),
                None => val,
            };
            rows.push(SummaryRow {
                key: node_name.to_owned(),
                value: formatted,
            });
        }
    }

    if rows.is_empty() {
        return None;
    }

    let sec = SummarySection {
        title: format!("Parsed Wire Highlights · {}", view.label),
        rows,
    };
    Some(render_summary_section(&sec, cx).into_any_element())
}

/// Render Stream Doctor issues scoped to the active frame/packet (or top issues for Header).
pub(super) fn render_entity_diagnostics(services: &AppServices, cx: &App) -> Option<AnyElement> {
    let tab = services.engine.read(cx).active_tab();
    let matched: Vec<_> = match tab.anchor {
        EntityAnchor::Frame(_) | EntityAnchor::SubUnit(_) if tab.selected_frame.is_some() => {
            let target_fid = tab.selected_frame?;
            tab.session
                .diagnostics
                .iter()
                .filter(|d| d.frame_id == Some(target_fid))
                .cloned()
                .collect()
        }
        EntityAnchor::Packet(pid) => tab
            .session
            .diagnostics
            .iter()
            .filter(|d| d.packet_id == Some(pid))
            .cloned()
            .collect(),
        EntityAnchor::ContainerHeader => tab.session.diagnostics.iter().take(4).cloned().collect(),
        _ => Vec::new(),
    };

    if matched.is_empty() {
        return None;
    }

    let has_err = matched
        .iter()
        .any(|d| d.severity == DiagnosticSeverity::Error);
    let border_col = if has_err {
        colors::error_crimson()
    } else {
        colors::warn_amber()
    };

    Some(
        div()
            .w_full()
            .p_2()
            .rounded_md()
            .bg(colors::bg_panel())
            .border_1()
            .border_color(border_col)
            .flex()
            .flex_col()
            .gap_1()
            .children(matched.into_iter().take(3).map(|issue| {
                let diag_id = issue.id;
                let svc = services.clone();
                let badge = match issue.severity {
                    DiagnosticSeverity::Error => StatusBadge::new("ERROR").danger(),
                    DiagnosticSeverity::Warning => StatusBadge::new("WARN").warn(),
                    DiagnosticSeverity::Info => StatusBadge::new("INFO").config(),
                };
                div()
                    .id(("stage-diag", diag_id.0 as usize))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .text_xs()
                    .cursor_pointer()
                    .on_click(move |_ev, window, cx| {
                        svc.dispatch(
                            AppCommand::SelectAnchor(EntityAnchor::Issue(diag_id)),
                            Some(window),
                            cx,
                        );
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(badge)
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(colors::text_primary())
                                    .child(issue.code),
                            )
                            .child(
                                div()
                                    .text_color(colors::text_secondary())
                                    .truncate()
                                    .child(issue.title),
                            ),
                    )
                    .when_some(issue.timestamp_ms, |el, ts| {
                        el.child(
                            div()
                                .flex_none()
                                .text_color(colors::text_muted())
                                .child(format!("{ts} ms")),
                        )
                    })
            }))
            .into_any_element(),
    )
}
