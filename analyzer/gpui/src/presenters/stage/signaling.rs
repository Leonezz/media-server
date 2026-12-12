use analyzer_app::{AppCommand, InspectorTab, StageDataKind, WorkspaceMode};
use analyzer_core::{ByteBacking, InspectTarget};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder,
};
use gpui_kit::component::{Sizable as _, button::Button, theme::ActiveTheme as _};

use crate::{
    actions::ToggleReviewMode,
    components::StatusBadge,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::{render_entity_diagnostics, render_summary_section, render_syntax_highlights},
    },
    slots::{StageShell, StageSlotContribution},
    theme::colors,
};

/// The three stages share layout, but each can be replaced independently.
pub enum MessageStagePresenter {
    Metadata,
    Transport,
    Signaling,
}

impl StagePresenter for MessageStagePresenter {
    fn key(&self) -> &'static str {
        match self {
            Self::Metadata => "metadata",
            Self::Transport => "transport",
            Self::Signaling => "signaling",
        }
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        // Connection records and protocol messages share the same field viewer.
        let (direction, protocol, headline, sections, preview, transport) = match ctx.stage {
            StageDataKind::Metadata {
                label,
                protocol,
                headline,
                sections,
            } => (*label, protocol, headline, sections, None, None),
            StageDataKind::Transport {
                id,
                direction,
                protocol,
                headline,
                sections,
                preview,
            } => (
                *direction,
                protocol,
                headline,
                sections,
                preview.as_ref(),
                Some(*id),
            ),
            StageDataKind::Signaling {
                direction,
                protocol,
                headline,
                sections,
                preview,
            } => (
                direction.badge(),
                protocol,
                headline,
                sections,
                preview.as_ref(),
                None,
            ),
            _ => return div().into_any_element(),
        };
        let packet_links = transport.and_then(|id| {
            let tab = ctx.services.engine.read(cx).active_tab();
            let view = tab.inspect_view.as_ref()?;
            let count = view.transport_packet_nodes().count();
            (count != 0).then_some((id, count))
        });
        let mono_font = cx.theme().mono_font_family.clone();
        // Target the first marker so the existing inspector also unfolds both
        // the script_data scope and its first AMF value, even after a collapse.
        let inspect_action = ctx
            .services
            .engine
            .read(cx)
            .active_tab()
            .inspect_view
            .as_ref()
            .and_then(|view| {
                if matches!(view.backing, ByteBacking::Http { .. }) {
                    return view
                        .tree
                        .nodes
                        .first()
                        .map(|node| ("Inspect HTTP", node.id));
                }
                if view.target != InspectTarget::FlvTag {
                    return None;
                }
                view.tree
                    .nodes
                    .iter()
                    .skip_while(|node| node.name() != "script_data")
                    .find(|node| node.name() == "marker")
                    .map(|node| ("Inspect AMF0", node.id))
            });

        let mut body = div()
            .id((gpui::ElementId::from("message-scroll"), self.key()))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_3();

        if let Some(diag) = render_entity_diagnostics(ctx.services, cx) {
            body = body.child(diag);
        }

        body = body
            .when_some(inspect_action, |el, (label, id)| {
                let svc = ctx.services.clone();
                el.child(
                    div().flex().child(
                        Button::new("inspect-message")
                            .small()
                            .outline()
                            .label(label)
                            .tooltip("Open fields and their bytes in Syntax & Hex")
                            .on_click(move |_, window, cx| {
                                if svc.engine.read(cx).engine.mode == WorkspaceMode::Review {
                                    window.dispatch_action(Box::new(ToggleReviewMode), cx);
                                }
                                svc.dispatch(
                                    AppCommand::SetInspectorTab(InspectorTab::SyntaxHex),
                                    Some(window),
                                    cx,
                                );
                                svc.dispatch(AppCommand::SelectSyntaxNode(id), Some(window), cx);
                            }),
                    )
                    .gap_2()
                    .flex_wrap()
                    .when_some(packet_links, |row, (id, count)| {
                        let svc = ctx.services.clone();
                        row.child(
                            Button::new("show-transport-packets")
                                .label(if count == 1 { "View 1 FLV packet in tree".to_owned() } else { format!("View {count} FLV packets in tree") })
                                .small()
                                .outline()
                                .tooltip("Expand the data in Syntax & Hex and the Transport list. The count includes partial packets.")
                                .on_click(move |_, window, cx| {
                                    if svc.engine.read(cx).engine.mode == WorkspaceMode::Review {
                                        window.dispatch_action(Box::new(ToggleReviewMode), cx);
                                    }
                                    svc.dispatch(AppCommand::RevealTransportPackets(id), Some(window), cx);
                                }),
                        )
                    }),
                )
            })
            .children(sections.iter().map(|sec| render_summary_section(sec, cx)))
            .when_some(preview.cloned(), |el, (label, text)| {
                el.child(
                    div()
                        .p_3()
                        .rounded_md()
                        .bg(colors::bg_panel())
                        .border_1()
                        .border_color(colors::border())
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(colors::text_secondary())
                                .child(label),
                        )
                        .child(
                            div()
                                .font_family(mono_font)
                                .text_xs()
                                .text_color(colors::text_primary())
                                .child(text),
                        ),
                )
            });

        if let Some(highlights) = render_syntax_highlights(ctx.services, cx) {
            body = body.child(highlights);
        }

        StageShell::new(body)
            .header_left(StatusBadge::new(direction).accent())
            .header_left(StatusBadge::new(protocol.clone()).config())
            .header_right(
                div()
                    .text_xs()
                    .text_color(colors::text_primary())
                    .child(headline.clone()),
            )
            .with_contributions(contributions)
            .into_any_element()
    }
}
