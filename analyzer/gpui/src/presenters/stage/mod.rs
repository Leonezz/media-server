pub mod config;
pub mod signaling;

pub use config::ConfigStagePresenter;
pub use signaling::MessageStagePresenter;

use analyzer_app::{AppCommand, SessionState, SummaryRow, SummarySection};
use analyzer_core::{DiagnosticIssue, DiagnosticSeverity, EntityAnchor};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, Styled, div,
    prelude::FluentBuilder, px,
};
use rust_i18n::t;
use wire_codec::SyntaxValue;

use crate::{
    components::{StatusBadge, data},
    design::{colors, metrics},
    stores::AppServices,
};

/// A compact inspector needs all of its width for a single measurement.
/// The same section can fit two columns on the main work surface.
pub(crate) fn render_summary_section(sec: &SummarySection) -> impl IntoElement {
    let column = |rows: &[SummaryRow], i| {
        div()
            .id((gpui::SharedString::from(sec.title.clone()), i))
            .flex_1()
            .flex_basis(metrics().font * 22.)
            .min_w_0()
            .flex()
            .flex_col()
            .children(rows.iter().enumerate().map(|(index, row)| {
                div()
                    .id(("stage-value", index))
                    .w_full()
                    .child(data::fact(row.key.clone(), row.value.clone()))
            }))
    };
    let split = if sec.rows.len() < 4 {
        sec.rows.len()
    } else {
        sec.rows.len().div_ceil(2)
    };
    let (first, rest) = sec.rows.split_at(split);
    div()
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        .child(data::section(sec.title.clone()))
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .gap_x_3()
                .child(column(first, 0usize))
                .when(!rest.is_empty(), |row| row.child(column(rest, 1usize))),
        )
}

/// Extract up to 12 informative leaf wire fields from the active tab's `InspectView`
/// and present them as a dense `SummarySection` card in media stage.
pub(crate) fn render_syntax_highlights(services: &AppServices, cx: &App) -> Option<AnyElement> {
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
        title: t!("present_summary", summary = view.label).into_owned(),
        rows,
    };
    Some(render_summary_section(&sec).into_any_element())
}

/// The compact video indicator and the expanded report must refer to the
/// same frame, packet or header, including when a sub-unit is selected.
pub(crate) fn entity_issues(tab: &SessionState) -> Vec<&DiagnosticIssue> {
    match tab.selection.anchor {
        EntityAnchor::Frame(_) | EntityAnchor::SubUnit(_) => tab
            .selection
            .selected_frame
            .map(|id| tab.session.issues_for_frame(id))
            .unwrap_or_default(),
        EntityAnchor::Packet(pid) => tab.session.issues_for_packet(pid).collect(),
        EntityAnchor::ContainerHeader => tab
            .session
            .prioritized_diagnostics()
            .iter()
            .take(4)
            .filter_map(|id| tab.session.diagnostics.get(id.0 as usize))
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn render_entity_diagnostics(services: &AppServices, cx: &App) -> Option<AnyElement> {
    let tab = services.engine.read(cx).active_tab();
    let matched = entity_issues(tab);
    if matched.is_empty() {
        return None;
    }

    let highest = matched
        .iter()
        .map(|d| d.severity)
        .min()
        .unwrap_or(DiagnosticSeverity::Info);
    let border_col = stage_border_color(highest);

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
                    DiagnosticSeverity::Error => StatusBadge::new(t!("filter_bar_errors")).danger(),
                    DiagnosticSeverity::Warning => StatusBadge::new(t!("present_warning")).warn(),
                    DiagnosticSeverity::Info => StatusBadge::new(t!("present_info")).config(),
                };
                let (title, detail) = crate::widgets::evidence::describe(&tab.session, issue);
                let title = title.into_owned();
                data::action_row(
                    ("stage-diag", diag_id.0 as usize),
                    t!("present_details", name = title, details = detail).into_owned(),
                )
                .py(px(2.))
                .px_0()
                .justify_between()
                .text_size(metrics().small)
                .on_click(move |_ev, window, cx| {
                    svc.dispatch(
                        AppCommand::OpenInView {
                            view: analyzer_app::AnalysisView::Bitstream,
                            anchor: EntityAnchor::Issue(diag_id),
                        },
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
                                .child(issue.code.clone()),
                        )
                        .child(
                            div()
                                .text_color(colors::text_secondary())
                                .truncate()
                                .child(title),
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

/// Keep syntax, reconstruction and presentation selectable independently
/// even when the installation has no pixel decoder for this track.
pub(crate) fn render_presentation(services: &AppServices, cx: &App) -> Option<AnyElement> {
    use analyzer_app::{PresentationLink, project_presentation};
    use gpui::StatefulInteractiveElement as _;
    let tab = services.engine.read(cx).active_tab();
    let record = tab.selection.selected_frame?;
    let panel = project_presentation(&tab.session, record)?;
    let active = tab.selection.analysis;
    let button = |link: PresentationLink, order: usize| {
        let handle = services.clone();
        let key = link.key;
        div()
            .id(("presentation-link", order))
            .role(gpui::Role::Button)
            .aria_label(link.label.clone())
            .min_w_0()
            .px_2()
            .py(px(2.))
            .rounded_sm()
            .cursor_pointer()
            .truncate()
            .text_xs()
            .text_color(colors::accent())
            .when(active == Some(key), |el| el.bg(colors::selected()))
            .hover(|el| el.bg(colors::bg_elevated()))
            .child(link.label)
            .on_click(move |_, w, cx| {
                let command = if matches!(key.entity, analyzer_core::AnalysisEntity::Unit(_)) {
                    let Some(anchor) = handle
                        .engine
                        .read(cx)
                        .active_tab()
                        .session
                        .resolve_analysis(key)
                    else {
                        return;
                    };
                    AppCommand::OpenInView {
                        view: analyzer_app::AnalysisView::Bitstream,
                        anchor,
                    }
                } else {
                    AppCommand::SelectAnalysis(key)
                };
                handle.dispatch(command, Some(w), cx)
            })
    };
    let mut link_id = 0;
    let mut link = |entry| {
        let item = button(entry, link_id);
        link_id += 1;
        item
    };
    let rows = panel.rows.into_iter().map(|row| {
        let main = div()
            .flex_none()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_1()
            .text_xs()
            .child(link(row.action))
            .when_some(row.picture, |el, entry| el.child("→").child(link(entry)))
            .when_some(row.display, |el, entry| el.child("→").child(link(entry)))
            .child(
                div()
                    .px_2()
                    .text_color(colors::text_secondary())
                    .child(row.note),
            );
        div().flex_none().flex().flex_col().child(main).child(
            div()
                .flex()
                .flex_wrap()
                .pl_2()
                .gap_1()
                .children(row.units.into_iter().map(&mut link))
                .when(row.units_omitted != 0, |el| {
                    el.child(format!("+{}", row.units_omitted))
                }),
        )
    });
    Some(
        div()
            .id(("presentation-rows", record.0 as usize))
            .w_full()
            .max_h(px(172.))
            .overflow_y_scroll()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(2.))
            .px_2()
            .py_1()
            .bg(colors::bg_surface())
            .text_color(colors::text_muted())
            .text_xs()
            .child(t!(panel.title).into_owned())
            .children(rows)
            .when(panel.omitted != 0, |el| {
                el.child(t!("presentation_more", count = panel.omitted).into_owned())
            })
            .into_any_element(),
    )
}

fn stage_border_color(severity: DiagnosticSeverity) -> gpui::Hsla {
    match severity {
        DiagnosticSeverity::Error => colors::danger(),
        DiagnosticSeverity::Warning => colors::warning(),
        DiagnosticSeverity::Info => colors::config(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_border_uses_info_tint_for_info_only_diagnostics() {
        assert_eq!(
            stage_border_color(DiagnosticSeverity::Error),
            colors::danger()
        );
        assert_eq!(
            stage_border_color(DiagnosticSeverity::Warning),
            colors::warning()
        );
        assert_eq!(
            stage_border_color(DiagnosticSeverity::Info),
            colors::config()
        );
    }
}
