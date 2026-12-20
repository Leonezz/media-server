use analyzer_app::{AnalysisView, AppCommand, InspectorTab, MetadataKind, StageDataKind};
use analyzer_core::ByteBacking;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder,
};
use gpui_kit::component::theme::ActiveTheme as _;
use rust_i18n::t;

use crate::{
    components::slots::{StageShell, StageSlotContribution},
    components::{StatusBadge, action},
    design::colors,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::{render_entity_diagnostics, render_summary_section, render_syntax_highlights},
    },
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
                kind,
                protocol,
                headline,
                sections,
            } => {
                let label = match kind {
                    MetadataKind::Packet => t!("present_packet"),
                    MetadataKind::Container => t!("stage_container_metadata"),
                    MetadataKind::Codec => t!("present_metadata"),
                };
                (label, protocol, headline, sections, None, None)
            }
            StageDataKind::Transport {
                id,
                direction,
                protocol,
                headline,
                sections,
                preview,
            } => (
                direction.clone(),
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
        let tab = ctx.services.engine.read(cx).active_tab();
        // The selected split tag owns another node namespace. Stage actions
        // still describe the enclosing HTTP record.
        let enclosing = tab.packet_branch.as_ref().filter(|_| transport.is_some());
        let view = enclosing
            .map(|branch| &branch.parent)
            .or(tab.inspect_view.as_ref());
        let packet_links = transport.and_then(|id| {
            let count = view?.transport_packet_nodes().count();
            (count != 0).then_some((id, count))
        });
        let mono_font = cx.theme().mono_font_family.clone();
        // Target the first marker so the existing inspector also unfolds both
        // the script_data scope and its first AMF value, even after a collapse.
        let inspect_action = view.and_then(|view| {
            if matches!(view.backing, ByteBacking::Transport { .. }) {
                return view
                    .tree
                    .nodes
                    .first()
                    .map(|node| (t!("present_http"), node.id));
            }
            if !view.profile.packet_envelope {
                return None;
            }
            view.tree
                .nodes
                .iter()
                .skip_while(|node| node.name() != "script_data")
                .find(|node| node.name() == "marker")
                .map(|node| (t!("present_amf"), node.id))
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

        if let Some((label, id)) = inspect_action {
            let svc = ctx.services.clone();
            let leave_packet = enclosing.is_some();
            let inspect = action("inspect-message")
                .outline()
                .label(label)
                .tooltip(t!("present_syntax"))
                .on_click(move |_, w, cx| {
                    svc.dispatch(
                        AppCommand::SetAnalysisView(AnalysisView::Bitstream),
                        Some(w),
                        cx,
                    );
                    svc.dispatch(
                        AppCommand::SetInspectorTab(InspectorTab::SyntaxHex),
                        Some(w),
                        cx,
                    );
                    if leave_packet {
                        svc.dispatch(AppCommand::LeavePacket, Some(w), cx);
                    }
                    svc.dispatch(AppCommand::SelectSyntaxNode(id), Some(w), cx);
                });
            let mut actions = div().flex().gap_2().flex_wrap().child(inspect);
            if let Some((id, count)) = packet_links {
                let svc = ctx.services.clone();
                let expand = action("show-transport-packets")
                    .outline()
                    .label(t!("present_linked", count = count).into_owned())
                    .tooltip(t!("present_chunk_hint"))
                    .on_click(move |_, w, cx| {
                        svc.dispatch(
                            AppCommand::SetAnalysisView(AnalysisView::Bitstream),
                            Some(w),
                            cx,
                        );
                        svc.dispatch(AppCommand::RevealTransportPackets(id), Some(w), cx);
                    });
                actions = actions.child(expand);
            }
            body = body.child(actions);
        }
        body = body
            .when(
                matches!(
                    ctx.stage,
                    StageDataKind::Metadata {
                        kind: MetadataKind::Codec | MetadataKind::Container,
                        ..
                    }
                ),
                |el| el.children(super::render_presentation(ctx.services, cx)),
            )
            .children(sections.iter().map(render_summary_section))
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
