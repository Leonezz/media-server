use super::*;
use rust_i18n::t;

impl BitstreamView {
    pub(super) fn render_problems_tab(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.services.engine.read(cx).active_tab();
        let session = tab.session.clone();
        let problem_ids = tab.problem_list();
        if problem_ids.is_empty() {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(colors::text_secondary())
                .child(t!("bitstream_no_issues"))
                .into_any_element();
        }
        let selected = tab.selection.selected_issue;
        let selected_row = selected.and_then(|id| problem_ids.iter().position(|&item| item == id));
        let target = (tab.id, tab.problem_group_filter.clone(), selected);
        let row_height = (crate::design::metrics().row * 2.2).ceil();
        let scroll = self.problem_scroll.layout(row_height, selected_row);
        if self.problem_target != Some(target.clone()) {
            scroll.scroll_to_item(selected_row.unwrap_or(0), ScrollStrategy::Nearest);
            self.problem_target = Some(target);
        }

        let services = self.services.clone();
        gpui::uniform_list(
            ("problems", tab.id.0),
            problem_ids.len(),
            move |range, _, _| {
                range
                    .map(|idx| {
                        let issue = &session.diagnostics[problem_ids[idx].0 as usize];
                        let id = issue.id;
                        let selected = selected == Some(id);
                        let severity = issue.severity;
                        let color = match severity {
                            DiagnosticSeverity::Error => colors::danger(),
                            DiagnosticSeverity::Warning => colors::warning(),
                            DiagnosticSeverity::Info => colors::config(),
                        };
                        let location = match (issue.frame_id, issue.packet_id) {
                            (Some(frame), Some(packet)) => {
                                t!("bitstream_frame_packet", frame = frame.0, packet = packet.0)
                                    .into_owned()
                            }
                            (Some(frame), None) => t!("status_frame", frame = frame.0).into_owned(),
                            (None, Some(packet)) => {
                                t!("status_packet", packet = packet.0).into_owned()
                            }
                            (None, None) => t!("stage_source").into_owned(),
                        };
                        let (title, detail) = crate::widgets::evidence::describe(&session, issue);
                        let tooltip = format!("{} · {title}\n{detail}", issue.code);
                        let svc = services.clone();
                        div()
                            .id(("problem-row", idx))
                            .w_full()
                            .h(row_height)
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_3()
                            .text_xs()
                            .border_b_1()
                            .border_color(colors::border())
                            .bg(if selected {
                                colors::field_dim()
                            } else {
                                colors::bg_panel()
                            })
                            .when(!selected, |el| {
                                el.hover(|style| style.bg(colors::bg_elevated()))
                            })
                            .cursor_pointer()
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .on_click(move |_ev, window, cx| {
                                svc.dispatch(
                                    AppCommand::SelectAnchor(EntityAnchor::Issue(id)),
                                    Some(window),
                                    cx,
                                );
                            })
                            .child(
                                div()
                                    .w(px(54.))
                                    .flex_none()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(color)
                                    .child(severity.label()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .child(title.into_owned()),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_color(colors::text_muted())
                                                    .child(issue.code.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_color(colors::text_secondary())
                                            .child(detail),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .flex_col()
                                    .items_end()
                                    .gap_1()
                                    .text_color(colors::text_secondary())
                                    .child(location)
                                    .when_some(issue.timestamp_ms, |el, ms| {
                                        el.child(
                                            div()
                                                .text_color(colors::text_muted())
                                                .child(format!("{ms} ms")),
                                        )
                                    }),
                            )
                    })
                    .collect()
            },
        )
        .track_scroll(scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .into_any_element()
    }
}
