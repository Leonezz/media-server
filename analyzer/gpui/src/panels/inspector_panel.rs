use std::{
    collections::HashSet,
    sync::{Arc, Weak},
};

use analyzer_app::{
    AppCommand, InspectorDataMode, InspectorTab, ScrollRequest, ScrollTarget, SessionState,
    actions_for_syntax_node,
};
use analyzer_core::{
    ByteBacking, ByteSource, DiagnosticSeverity, EntityAnchor, InspectView, PayloadKind,
};
use gpui::{
    App, ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Render, ScrollHandle, ScrollStrategy, StatefulInteractiveElement,
    Styled, Subscription, UniformListScrollHandle, Window, assets::IconName, div,
    prelude::FluentBuilder, px, rems,
};
use gpui_kit::component::{
    Icon, Selectable as _, Sizable as _,
    breadcrumb::{Breadcrumb, BreadcrumbItem},
    button::{Button, ButtonGroup, ButtonVariants as _},
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    menu::{ContextMenuExt as _, PopupMenuItem},
    resizable::{h_resizable, resizable_panel},
    tab::{Tab, TabBar},
    theme::ActiveTheme as _,
    tooltip::Tooltip,
};
use wire_codec::{FieldRole, NodeId, NodeStatus, SyntaxNode, SyntaxValue};

use crate::{
    actions::{NextProblem, PrevProblem},
    components::{KeyValueRow, PanelHeader, StatusBadge},
    presenters::{InspectorRenderContext, PresenterRegistry},
    stores::AppServices,
    theme::colors,
};

pub struct InspectorPanel {
    services: AppServices,
    hex_scroll_handle: UniformListScrollHandle,
    problem_scroll: UniformListScrollHandle,
    problem_target: Option<(analyzer_app::SessionId, Option<analyzer_core::DiagnosticId>)>,
    tree_scroll: UniformListScrollHandle,
    text_scroll: ScrollHandle,
    reveal: InspectorReveal,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

/// A matching selection command may be repeated to reveal a field after a manual scroll.
/// Ordinary paints and live appends must leave both scroll positions untouched.
#[derive(Default)]
struct InspectorReveal {
    view: Weak<InspectView>,
    http_record: Option<(analyzer_app::SessionId, analyzer_core::TransportId)>,
    row: Option<usize>,
    node: Option<NodeId>,
    byte: Option<usize>,
    mode: InspectorDataMode,
    consumed_seq: u64,
}

impl InspectorReveal {
    fn update(
        &mut self,
        tab: &SessionState,
        row: Option<usize>,
        request: Option<&ScrollRequest>,
    ) -> Option<usize> {
        let view = tab.inspect_view.as_ref()?;
        let node = tab.selection.selected_node_id;
        let byte = tab.selection.selected_byte_offset;
        let explicit = request.filter(|req| {
            req.session_id == tab.id
                && req.seq > self.consumed_seq
                && match req.target {
                    ScrollTarget::SyntaxNode(id) => node == Some(id),
                    ScrollTarget::HexByte(offset) => byte == Some(offset),
                    _ => false,
                }
        });
        let view_id = Arc::downgrade(view);
        // Appending late packet links can replace the Arc without changing
        // the inspected HTTP bytes. Keep manual scroll positions in that case.
        let http_record = match view.backing {
            ByteBacking::Http { transport_id, .. } => Some((tab.id, transport_id)),
            _ => None,
        };
        let changed = if http_record.is_some() {
            self.http_record != http_record
        } else {
            !self.view.ptr_eq(&view_id)
        };
        let changed = changed
            || self.row != row
            || self.node != node
            || self.byte != byte
            || self.mode != tab.inspector_data_mode;
        if !changed && explicit.is_none() {
            return None;
        }
        *self = Self {
            view: view_id,
            http_record,
            row,
            node,
            byte,
            mode: tab.inspector_data_mode,
            consumed_seq: explicit.map_or(self.consumed_seq, |r| r.seq),
        };
        let start = view.tree.get(node?)?.span.byte_range().start;
        let last_byte = view.raw_bytes.len().checked_sub(1)?;
        Some(byte.unwrap_or(start).min(last_byte))
    }
}

impl EventEmitter<PanelEvent> for InspectorPanel {}

impl Focusable for InspectorPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for InspectorPanel {
    fn panel_name(&self) -> &'static str {
        "yams.inspector"
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }
}

impl DockPanel for InspectorPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "ZONE 4 · INSPECTOR & STREAM DOCTOR"
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl InspectorPanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            hex_scroll_handle: UniformListScrollHandle::new(),
            problem_scroll: UniformListScrollHandle::new(),
            problem_target: None,
            tree_scroll: UniformListScrollHandle::new(),
            text_scroll: ScrollHandle::new(),
            reveal: InspectorReveal::default(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub],
        }
    }

    fn render_syntax_and_hex(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (inspect_view_opt, inspect_error) = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            let message = tab.inspect_error.clone().or_else(|| {
                match tab.selection.anchor {
                    EntityAnchor::Transport(id) => tab
                        .session
                        .transport_event(id)
                        .and_then(|e| e.no_bytes_reason()),
                    EntityAnchor::Signaling(id) => tab
                        .session
                        .signaling_event(id)
                        .and_then(|e| e.no_bytes_reason()),
                    _ => None,
                }
                .map(str::to_owned)
            });
            (tab.inspect_view.clone(), message)
        };

        let breadcrumb = {
            let store = self.services.engine.read(cx);
            self.render_breadcrumb_bar(store.active_tab())
                .into_any_element()
        };
        let sticky_watch = {
            let store = self.services.engine.read(cx);
            (!store.active_tab().watched_fields.is_empty()).then(|| {
                self.render_sticky_watch(store.active_tab())
                    .into_any_element()
            })
        };

        let inspect_body = match inspect_view_opt {
            Some(view) => self
                .render_inspect_body(&view, window, cx)
                .into_any_element(),
            None => div()
                .flex_1()
                .p_4()
                .text_xs()
                .text_color(colors::text_muted())
                .child(
                    inspect_error
                        .unwrap_or_else(|| "No inspectable wire layer selected.".to_owned()),
                )
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(breadcrumb)
            .when_some(sticky_watch, |el, watch| el.child(watch))
            .child(inspect_body)
    }

    fn render_breadcrumb_bar(&self, tab: &SessionState) -> impl IntoElement {
        let mut breadcrumb = Breadcrumb::new();
        let mut span_readout: Option<String> = None;

        if let Some(view) = &tab.inspect_view {
            let base_offset = match &view.backing {
                ByteBacking::StreamSlice { layer_range, .. } => layer_range.start,
                ByteBacking::Reassembled { .. }
                | ByteBacking::Redacted { .. }
                | ByteBacking::Http { .. } => 0,
            };
            let target_id = tab.selection.selected_node_id;
            if let Some(sel_id) = target_id {
                let chain = view.tree.ancestors_and_self(sel_id);
                let last_idx = chain.len().saturating_sub(1);
                for (i, nid) in chain.into_iter().enumerate() {
                    let Some(node) = view.tree.get(nid) else {
                        continue;
                    };
                    let svc_sel = self.services.clone();
                    let mut item = BreadcrumbItem::new(node.display_name()).on_click(
                        move |_ev, window, cx| {
                            svc_sel.dispatch(AppCommand::SelectSyntaxNode(nid), Some(window), cx);
                        },
                    );
                    if i == last_idx {
                        item = item
                            .text_color(colors::accent_blue())
                            .font_weight(gpui::FontWeight::SEMIBOLD);
                        let abs_byte = base_offset + node.span.start.byte as usize;
                        span_readout = Some(format!(
                            "0x{abs_byte:06x}:{} · {}b",
                            node.span.start.bit, node.span.effective_bits
                        ));
                    }
                    breadcrumb = breadcrumb.child(item);
                }
            } else {
                breadcrumb = breadcrumb.child(BreadcrumbItem::new("Select a field or byte"));
            }
        } else {
            breadcrumb = breadcrumb.child(BreadcrumbItem::new("Syntax Path"));
        }

        div()
            .w_full()
            .px_2()
            .py(px(5.))
            .bg(colors::bg_surface())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .text_xs()
                    .child(breadcrumb),
            )
            .when_some(span_readout, |el, txt| {
                el.child(div().text_xs().text_color(colors::text_muted()).child(txt))
            })
    }

    fn render_sticky_watch(&self, tab: &SessionState) -> impl IntoElement + use<> {
        let items = tab.watched_fields.iter().enumerate().map(|(idx, path)| {
            let node = tab
                .inspect_view
                .as_ref()
                .and_then(|v| v.tree.find_by_path(path));
            let current = node.map(|n| n.formatted_value());
            let previous = tab.prev_watch_values.get(path);
            let changed = matches!((&current, previous), (Some(c), Some(p)) if c != p);
            let value = match (current, previous, changed) {
                (Some(c), Some(p), true) => format!("{c} (Δ from {p})"),
                (Some(c), _, _) => c,
                _ => "—".to_owned(),
            };
            let select = self.services.clone();
            let unpin = self.services.clone();
            let path = path.clone();
            let label = node
                .map(|n| n.display_name().into_owned())
                .unwrap_or_else(|| path.clone());
            let tooltip = if node.is_some() {
                format!("Reveal {path}")
            } else {
                format!("{path} is unavailable")
            };
            let row = KeyValueRow::new(format!("{label} ="), value).accent(if changed {
                colors::warn_amber()
            } else {
                colors::accent_blue()
            });
            div()
                .flex_none()
                .flex()
                .items_center()
                .child(
                    div()
                        .id(("watch-chip", idx))
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                        .when_some(node.map(|n| n.id), |el, id| {
                            el.cursor_pointer().on_click(move |_, window, cx| {
                                select.dispatch(AppCommand::SelectSyntaxNode(id), Some(window), cx);
                            })
                        })
                        .child(row),
                )
                .child(
                    Button::new(("watch-remove", idx))
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .tooltip("Unpin from Watch")
                        .on_click(move |_, window, cx| {
                            unpin.dispatch(
                                AppCommand::ToggleWatchPath(path.clone()),
                                Some(window),
                                cx,
                            );
                        }),
                )
        });
        div()
            .id("inspector-watch")
            .w_full()
            .px_2()
            .py(px(3.))
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .overflow_x_scroll()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(colors::text_muted())
                    .child("Watch"),
            )
            .children(items)
    }

    fn render_inspect_body(
        &mut self,
        view: &Arc<InspectView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let data_mode = tab.inspector_data_mode;
        let visible_nodes = tab.visible_syntax_nodes();
        let selected_node = tab
            .selection
            .selected_node_id
            .and_then(|id| view.tree.get(id));
        let row = selected_node.and_then(|n| visible_nodes.iter().position(|id| *id == n.id));
        let reveal_byte = self.reveal.update(tab, row, store.last_scroll.as_ref());
        if let Some(index) = row.filter(|_| reveal_byte.is_some()) {
            self.tree_scroll
                .scroll_to_item(index, ScrollStrategy::Center);
        }
        let parents: HashSet<_> = view.tree.nodes.iter().filter_map(|n| n.parent).collect();
        // Build RFC-style bit-layout bar for active scope (direct children of selected node or its parent)
        let scope_id = selected_node.and_then(|n| {
            if parents.contains(&n.id) {
                Some(n.id)
            } else {
                n.parent.or(Some(n.id))
            }
        });
        let bit_layout_blocks: Vec<_> = scope_id
            .map(|sid| {
                view.tree
                    .nodes
                    .iter()
                    .filter(|n| n.parent == Some(sid) && n.span.effective_bits > 0)
                    .take(10)
                    .map(|n| {
                        let color = match n.role() {
                            FieldRole::Transient => colors::text_muted(),
                            FieldRole::Computed => colors::config_cyan(),
                            FieldRole::Scope => colors::keyframe_indigo(),
                            FieldRole::Stored => colors::accent_blue(),
                        };
                        (
                            n.id,
                            n.display_name().into_owned(),
                            n.span.effective_bits,
                            tab.selection.selected_node_id == Some(n.id),
                            color,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        let services = self.services.clone();
        let tree_view = view.clone();
        let has_layout_blocks = !bit_layout_blocks.is_empty();
        let tree_pane = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors::bg_panel())
            .when(has_layout_blocks, |el| {
                el.child(
                    div()
                        .w_full()
                        .px_2()
                        .py_1()
                        .bg(colors::bg_surface())
                        .border_b_1()
                        .border_color(colors::border())
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .overflow_hidden()
                        .children(bit_layout_blocks.into_iter().map(
                            |(nid, label, bits, is_sel, col)| {
                                let svc = self.services.clone();
                                let weight = (bits as f32).clamp(2.0, 64.0);
                                div()
                                    .id(("bit-block", nid.index()))
                                    .flex_grow(weight)
                                    .flex_basis(px(weight * 2.5))
                                    .min_w(px(40.))
                                    .h(px(22.))
                                    .px(px(5.))
                                    .rounded_sm()
                                    .bg(if is_sel {
                                        colors::accent_blue_dim()
                                    } else {
                                        colors::bg_panel()
                                    })
                                    .border_1()
                                    .border_color(if is_sel { colors::accent_blue() } else { col })
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .cursor_pointer()
                                    .on_click(move |_ev, window, cx| {
                                        svc.dispatch(
                                            AppCommand::SelectSyntaxNode(nid),
                                            Some(window),
                                            cx,
                                        );
                                    })
                                    .child(
                                        div()
                                            .font_family(mono_font.clone())
                                            .text_size(px(10.))
                                            .text_color(colors::text_primary())
                                            .truncate()
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .font_family(mono_font.clone())
                                            .text_size(px(9.))
                                            .text_color(colors::text_muted())
                                            .child(format!("{bits}b")),
                                    )
                            },
                        )),
                )
            })
            .child(
                gpui::uniform_list(
                    "syntax-tree-scroll",
                    visible_nodes.len(),
                    move |range, _, cx| {
                        let tab = services.engine.read(cx).active_tab();
                        range
                            .map(|index| {
                                let id = visible_nodes[index];
                                let node = &tree_view.tree.nodes[id.index()];
                                div()
                                    .h(px(26.))
                                    .w_full()
                                    .px_2()
                                    .py(px(1.))
                                    .child(render_syntax_row(
                                        &services,
                                        tab,
                                        &tree_view,
                                        node,
                                        parents.contains(&id),
                                        cx,
                                    ))
                                    .into_any_element()
                            })
                            .collect()
                    },
                )
                .track_scroll(&self.tree_scroll)
                .flex_1()
                .min_h_0()
                .w_full(),
            );

        let ebsp_set: HashSet<u32> = view.tree.ebsp_escapes.iter().copied().collect();
        let right_pane = self.render_right_data_pane(
            view,
            data_mode,
            selected_node,
            reveal_byte,
            &ebsp_set,
            window,
            cx,
        );
        let err_msg = view.error_message.clone();

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .when_some(err_msg, |el, err| {
                el.child(
                    div()
                        .w_full()
                        .px_2()
                        .py_1()
                        .bg(colors::error_crimson_dim())
                        .border_b_1()
                        .border_color(colors::error_crimson())
                        .text_xs()
                        .text_color(colors::error_crimson())
                        .child(format!("Partial Inspect Error: {err}")),
                )
            })
            .child(
                div().flex_1().min_h_0().w_full().child(
                    h_resizable("inspector-tree-hex-split")
                        .child(resizable_panel().child(tree_pane))
                        .child(resizable_panel().child(right_pane)),
                ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_right_data_pane(
        &mut self,
        view: &InspectView,
        data_mode: InspectorDataMode,
        selected_node: Option<&SyntaxNode>,
        reveal_byte: Option<usize>,
        ebsp_set: &HashSet<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_text = view.payload_kind == PayloadKind::TextUtf8;
        let show_text = is_text && data_mode == InspectorDataMode::Auto;

        let base_addr = match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => layer_range.start,
            ByteBacking::Reassembled { .. }
            | ByteBacking::Redacted { .. }
            | ByteBacking::Http { .. } => 0,
        };
        let (display_source, display_base, layer_local_range) = match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => {
                let source = self
                    .services
                    .engine
                    .read(cx)
                    .active_tab()
                    .session
                    .source
                    .clone();
                let clamped_end = layer_range.end.min(source.len());
                let clamped_start = layer_range.start.min(clamped_end);
                (source, 0usize, clamped_start..clamped_end)
            }
            ByteBacking::Reassembled { bytes, .. }
            | ByteBacking::Redacted { bytes }
            | ByteBacking::Http { bytes, .. } => (
                ByteSource::from_bytes("local", bytes.clone()),
                0,
                0..bytes.len(),
            ),
        };

        let backing_label = match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => format!(
                "Stream Range 0x{:06x}..0x{:06x} ({} B)",
                layer_range.start,
                layer_range.end,
                layer_range.len()
            ),
            ByteBacking::Reassembled { source_ranges, .. } => format!(
                "Reassembled Buffer ({} fragments · logical 0x000000..)",
                source_ranges.len()
            ),
            ByteBacking::Redacted { bytes } => {
                format!("Redacted transcript · {} B · local offsets", bytes.len())
            }
            ByteBacking::Http { kind, bytes, .. } => {
                format!("HTTP {} · {} B · local offsets", kind.label(), bytes.len())
            }
        };

        let presenter = cx
            .global::<PresenterRegistry>()
            .inspector_for(view, data_mode);
        let body = match presenter {
            Some(p) => {
                let ctx = InspectorRenderContext {
                    services: &self.services,
                    view,
                    base_addr,
                    display_source,
                    display_base,
                    layer_local_range,
                    hex_scroll_handle: &self.hex_scroll_handle,
                    selected_node,
                    text_scroll_handle: &self.text_scroll,
                    selected_byte: self
                        .services
                        .engine
                        .read(cx)
                        .active_tab()
                        .selection
                        .selected_byte_offset,
                    reveal_byte,
                    ebsp_set,
                };
                p.render(&ctx, window, cx)
            }
            None => div().into_any_element(),
        };

        let svc_txt = self.services.clone();
        let svc_hex = self.services.clone();

        div()
            .size_full()
            .bg(colors::bg_canvas())
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(26.))
                    .w_full()
                    .px_2()
                    .bg(colors::bg_surface())
                    .border_b_1()
                    .border_color(colors::border())
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .text_color(colors::text_secondary())
                            .child(backing_label),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(view.payload_kind == PayloadKind::EbspNal, |el| {
                                el.child(StatusBadge::custom(
                                    "EBSP 0x03 Tracked",
                                    colors::ebsp_purple_dim(),
                                    colors::ebsp_purple(),
                                ))
                            })
                            .when(is_text, |el| {
                                el.child(
                                    ButtonGroup::new("inspector-data-mode")
                                        .xsmall()
                                        .child({
                                            let btn = Button::new("mode-text-btn")
                                                .label("Text")
                                                .selected(show_text)
                                                .on_click(move |_ev, window, cx| {
                                                    svc_txt.dispatch(
                                                        AppCommand::SetInspectorDataMode(
                                                            InspectorDataMode::Auto,
                                                        ),
                                                        Some(window),
                                                        cx,
                                                    );
                                                });
                                            if show_text {
                                                btn.primary()
                                            } else {
                                                btn.outline()
                                            }
                                        })
                                        .child({
                                            let is_hex = data_mode == InspectorDataMode::ForceHex;
                                            let btn = Button::new("mode-hex-btn")
                                                .label("Hex")
                                                .selected(is_hex)
                                                .on_click(move |_ev, window, cx| {
                                                    svc_hex.dispatch(
                                                        AppCommand::SetInspectorDataMode(
                                                            InspectorDataMode::ForceHex,
                                                        ),
                                                        Some(window),
                                                        cx,
                                                    );
                                                });
                                            if is_hex { btn.primary() } else { btn.outline() }
                                        }),
                                )
                            }),
                    ),
            )
            .child(body)
    }

    fn render_problems_tab(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.services.engine.read(cx).active_tab();
        let session = tab.session.clone();
        if session.diagnostics.is_empty() {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(colors::text_secondary())
                .child("No problems detected in this session")
                .into_any_element();
        }
        let selected = tab.selection.selected_issue;
        let target = (tab.id, selected);
        if self.problem_target != Some(target) {
            self.problem_scroll.scroll_to_item(
                selected.map_or(0, |id| id.0 as usize),
                ScrollStrategy::Nearest,
            );
            self.problem_target = Some(target);
        }

        let services = self.services.clone();
        gpui::uniform_list(
            ("problems", tab.id.0),
            session.diagnostics.len(),
            move |range, _, _| {
                range
                    .map(|idx| {
                        let issue = &session.diagnostics[idx];
                        let id = issue.id;
                        let selected = selected == Some(id);
                        let severity = issue.severity;
                        let color = match severity {
                            DiagnosticSeverity::Error => colors::error_crimson(),
                            DiagnosticSeverity::Warning => colors::warn_amber(),
                            DiagnosticSeverity::Info => colors::config_cyan(),
                        };
                        let location = match (issue.frame_id, issue.packet_id) {
                            (Some(frame), Some(packet)) => {
                                format!("Frame #{} · Packet #{}", frame.0, packet.0)
                            }
                            (Some(frame), None) => format!("Frame #{}", frame.0),
                            (None, Some(packet)) => format!("Packet #{}", packet.0),
                            (None, None) => "Session".to_owned(),
                        };
                        let tooltip = format!("{} · {}\n{}", issue.code, issue.title, issue.detail);
                        let svc = services.clone();
                        div()
                            .id(("problem-row", idx))
                            .w_full()
                            .h(px(56.))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_3()
                            .text_xs()
                            .border_b_1()
                            .border_color(colors::border())
                            .bg(if selected {
                                colors::accent_blue_dim()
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
                                                    .child(issue.title.clone()),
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
                                            .child(issue.detail.clone()),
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
        .track_scroll(&self.problem_scroll)
        .flex_1()
        .min_h_0()
        .w_full()
        .into_any_element()
    }
}

impl Render for InspectorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (active_tab, issue_count, selected_issue, layer) = {
            let tab = self.services.engine.read(cx).active_tab();
            (
                tab.inspector_tab,
                tab.session.diagnostics.len(),
                tab.selection.selected_issue,
                tab.selection
                    .lineage_stack
                    .active_node()
                    .map(|node| node.role.label()),
            )
        };
        let header_actions = if active_tab == InspectorTab::Problems && issue_count > 0 {
            let prev = self.services.clone();
            let next = self.services.clone();
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_xs()
                .text_color(colors::text_secondary())
                .when_some(selected_issue, |el, id| {
                    el.child(format!("{} / {issue_count}", id.0 + 1))
                })
                .child(
                    ButtonGroup::new("problem-nav")
                        .xsmall()
                        .ghost()
                        .child(
                            Button::new("previous-problem")
                                .icon(IconName::ChevronUp)
                                .tooltip_with_action(
                                    "Previous problem",
                                    &PrevProblem,
                                    Some("AnalyzerWorkbench"),
                                )
                                .on_click(move |_, window, cx| {
                                    prev.dispatch(
                                        AppCommand::StepProblem { forward: false },
                                        Some(window),
                                        cx,
                                    );
                                }),
                        )
                        .child(
                            Button::new("next-problem")
                                .icon(IconName::ChevronDown)
                                .tooltip_with_action(
                                    "Next problem",
                                    &NextProblem,
                                    Some("AnalyzerWorkbench"),
                                )
                                .on_click(move |_, window, cx| {
                                    next.dispatch(
                                        AppCommand::StepProblem { forward: true },
                                        Some(window),
                                        cx,
                                    );
                                }),
                        ),
                )
        } else {
            div()
                .flex()
                .items_center()
                .gap_3()
                .text_xs()
                .text_color(colors::text_secondary())
                .when(active_tab == InspectorTab::SyntaxHex, |el| {
                    el.when(
                        layer.is_some() && window.viewport_size().width > px(600.),
                        |el| el.child(div().text_color(colors::text_muted()).child("↑ ↓  Field")),
                    )
                    .children(layer)
                })
        };
        let selected_idx = match active_tab {
            InspectorTab::SyntaxHex => 0,
            InspectorTab::Problems => 1,
        };
        let svc_tab = self.services.clone();

        div()
            .size_full()
            .min_w(px(320.))
            .bg(colors::bg_panel())
            .flex()
            .flex_col()
            .child(
                PanelHeader::new()
                    .left(
                        TabBar::new("inspector-tabs")
                            .underline()
                            .xsmall()
                            .selected_index(selected_idx)
                            .child(Tab::new().label("Syntax & Hex"))
                            .child(Tab::new().label(format!("Problems ({issue_count})")))
                            .on_click(move |idx, window, cx| {
                                let target = if *idx == 0 {
                                    InspectorTab::SyntaxHex
                                } else {
                                    InspectorTab::Problems
                                };
                                svc_tab.dispatch(
                                    AppCommand::SetInspectorTab(target),
                                    Some(window),
                                    cx,
                                );
                            }),
                    )
                    .right(header_actions),
            )
            .child(match active_tab {
                InspectorTab::SyntaxHex => {
                    self.render_syntax_and_hex(window, cx).into_any_element()
                }
                InspectorTab::Problems => {
                    self.reveal = InspectorReveal::default();
                    self.render_problems_tab(cx).into_any_element()
                }
            })
    }
}

fn render_syntax_row(
    services: &AppServices,
    tab: &SessionState,
    view: &InspectView,
    node: &SyntaxNode,
    has_children: bool,
    cx: &App,
) -> impl IntoElement + use<> {
    let mono_font = cx.theme().mono_font_family.clone();
    let total_bits = view.raw_bytes.len().saturating_mul(8).max(1) as f32;
    let target = view.target;
    let is_selected = tab.selection.selected_node_id == Some(node.id);
    let is_scope = matches!(node.value, SyntaxValue::Group);

    let full_path = view.tree.node_path(node.id);
    let packet = view.transport_packet(node.id);
    let lazy_packet = !has_children && matches!(packet, Some((_, true)));
    let is_collapsed = lazy_packet || tab.is_path_collapsed(view.target, &full_path);
    let is_pinned = tab.watched_fields.iter().any(|w| w == &full_path);

    let role_color = match node.role() {
        FieldRole::Transient => colors::text_muted(),
        FieldRole::Computed => colors::config_cyan(),
        FieldRole::Scope => colors::keyframe_indigo(),
        FieldRole::Stored => colors::text_primary(),
    };
    let status_border = match node.status {
        NodeStatus::Ok => {
            if is_selected {
                colors::accent_blue()
            } else {
                colors::bg_panel()
            }
        }
        NodeStatus::Truncated | NodeStatus::Invalid => colors::error_crimson(),
    };
    let raw_value = node.formatted_value();
    let span_offset_str = format!("@{}:{}", node.span.start.byte, node.span.start.bit);
    let bits_str = format!("{}b", node.span.effective_bits);
    // Reserve columns for the largest @byte:bit and bit count in the view.
    // These are minima: a wider font or a truncated field may need more room.
    let byte_digits = view.raw_bytes.len().max(1).ilog10() + 1;
    let bit_digits = view.raw_bytes.len().saturating_mul(8).max(1).ilog10() + 1;
    let offset_width = rems(((byte_digits + 3) as f32 * 0.5).max(3.125));
    let bits_width = rems(((bit_digits + 1) as f32 * 0.5 + 0.5).max(2.25));
    let start_bit = (node.span.start.byte as f32) * 8.0 + (node.span.start.bit as f32);
    let end_bit = (node.span.end.byte as f32) * 8.0 + (node.span.end.bit as f32);
    let span_start_frac = (start_bit / total_bits).clamp(0.0, 0.96);
    let span_width_frac = (((end_bit - start_bit).max(1.0)) / total_bits).clamp(0.04, 1.0);
    let depth_count = node.depth as usize;
    let nid = node.id;
    let svc_sel = services.clone();
    let svc_tog = services.clone();
    let svc_pin = services.clone();
    let svc_ctx = services.clone();
    let disclosure = if lazy_packet {
        AppCommand::ExpandTransportPacket(nid)
    } else {
        AppCommand::TogglePathCollapsed {
            target,
            path: full_path.clone(),
        }
    };
    let pin_path = full_path.clone();
    let ctx_path = full_path;
    let ctx_val = raw_value.clone();
    // The offset already has a dedicated column. Keep the packet number
    // readable alongside the fragment action, even in a narrow inspector.
    let display_value = if packet.is_some() {
        format!("{} B", node.span.byte_range().len())
    } else {
        raw_value
    };
    let ctx_pinned = is_pinned;
    let transport_action = if view.transport_payload() == Some(nid) && has_children {
        let count = view.transport_packet_nodes().count();
        let verb = if is_collapsed { "Expand" } else { "Collapse" };
        let unit = if count == 1 { "packet" } else { "packets" };
        Some((
            format!("{verb} {count} FLV {unit}"),
            "Show or hide the FLV packets inside this field. Partial packets span HTTP records.",
            disclosure.clone(),
        ))
    } else if let Some((id, false)) = packet {
        Some((
            "Open full packet ↗".to_owned(),
            "Only part of this packet is here. Inspect the complete FLV tag in the media stream.",
            AppCommand::SelectAnchor(EntityAnchor::Packet(id)),
        ))
    } else {
        None
    };
    let ctx_actions = actions_for_syntax_node(node);

    let bar_w = 44.0f32;
    let seg_x = (span_start_frac * bar_w).min(bar_w - 3.0);
    let seg_w = (span_width_frac * bar_w).clamp(3.0, bar_w - seg_x);

    div()
        .id(("syn-node", nid.index()))
        .w_full()
        .h(px(24.))
        .px_2()
        .rounded_sm()
        .bg(if is_selected {
            colors::accent_blue_dim()
        } else if is_scope {
            colors::bg_surface()
        } else {
            colors::bg_panel()
        })
        .border_1()
        .border_color(status_border)
        .when(!is_selected, |el| {
            el.hover(|style| style.bg(colors::bg_elevated()))
        })
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .text_xs()
        .cursor_pointer()
        .on_click(move |_ev, window, cx| {
            svc_sel.dispatch(AppCommand::SelectSyntaxNode(nid), Some(window), cx);
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap_1()
                .children((0..depth_count).map(|_| {
                    div()
                        .w(px(12.))
                        .h(px(18.))
                        .flex_none()
                        .border_l_1()
                        .border_color(colors::border_bright())
                }))
                .child(
                    div()
                        .w(px(16.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(has_children || lazy_packet, |el| {
                            el.child(
                                div()
                                    .id(("syn-toggle", nid.index()))
                                    .p(px(1.))
                                    .rounded_sm()
                                    .text_color(colors::text_secondary())
                                    .on_click(move |_ev, window, cx| {
                                        cx.stop_propagation();
                                        svc_tog.dispatch(disclosure.clone(), Some(window), cx);
                                    })
                                    .child(
                                        Icon::new(if is_collapsed {
                                            IconName::ChevronRight
                                        } else {
                                            IconName::ChevronDown
                                        })
                                        .xsmall(),
                                    ),
                            )
                        }),
                )
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded_full()
                        .flex_none()
                        .bg(role_color),
                )
                .child(
                    div()
                        .font_family(mono_font.clone())
                        .font_weight(if is_scope {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(role_color)
                        .truncate()
                        .when(packet.is_some(), |el| el.flex_none())
                        .child(node.display_name().into_owned()),
                )
                .when(!is_scope || packet.is_some(), |el| {
                    el.child(
                        div()
                            .font_family(mono_font.clone())
                            .text_color(colors::accent_blue())
                            .truncate()
                            .child(display_value),
                    )
                })
                .when_some(transport_action, |row, (label, tooltip, action)| {
                    let svc = services.clone();
                    row.child(
                        Button::new(("http-packets", nid.index()))
                            .xsmall()
                            .compact()
                            .outline()
                            .label(label)
                            .tooltip(tooltip)
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                svc.dispatch(action.clone(), Some(window), cx);
                            }),
                    )
                })
                .when_some(node.meaning.as_deref().map(str::to_owned), |el, meaning| {
                    el.child(StatusBadge::custom(
                        meaning,
                        colors::bg_elevated(),
                        colors::config_cyan(),
                    ))
                }),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .relative()
                        .w(px(bar_w))
                        .h(px(5.))
                        .rounded_sm()
                        .bg(colors::bg_canvas())
                        .border_1()
                        .border_color(colors::border())
                        .child(
                            div()
                                .absolute()
                                .left(px(seg_x))
                                .top(px(0.))
                                .w(px(seg_w))
                                .h(px(3.))
                                .bg(if is_selected {
                                    colors::accent_blue()
                                } else {
                                    role_color
                                }),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .min_w(offset_width)
                        .whitespace_nowrap()
                        .font_family(mono_font.clone())
                        .text_right()
                        .text_color(colors::text_muted())
                        .child(span_offset_str),
                )
                .child(
                    div()
                        .flex_none()
                        .min_w(bits_width)
                        .whitespace_nowrap()
                        .font_family(mono_font)
                        .text_center()
                        .child(StatusBadge::new(bits_str)),
                )
                .child(
                    div()
                        .id(("pin-node", nid.index()))
                        .tooltip(move |window, cx| {
                            Tooltip::new(if is_pinned {
                                "Unpin from Watch"
                            } else {
                                "Pin to Watch"
                            })
                            .build(window, cx)
                        })
                        .p(px(2.))
                        .rounded_sm()
                        .text_color(if is_pinned {
                            colors::warn_amber()
                        } else {
                            colors::text_muted()
                        })
                        .on_click(move |_ev, window, cx| {
                            cx.stop_propagation();
                            svc_pin.dispatch(
                                AppCommand::ToggleWatchPath(pin_path.clone()),
                                Some(window),
                                cx,
                            );
                        })
                        .child(Icon::new(IconName::Star).xsmall()),
                ),
        )
        .context_menu(move |mut menu, _window, _cx| {
            if !ctx_actions.is_empty() {
                for act in &ctx_actions {
                    let svc = svc_ctx.clone();
                    let action_target = act.target.clone();
                    menu = menu.item(PopupMenuItem::new(act.label.clone()).on_click(
                        move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::ExecuteSemanticAction(action_target.clone()),
                                Some(w),
                                cx,
                            );
                        },
                    ));
                }
                menu = menu.separator();
            }
            let svc_w = svc_ctx.clone();
            let watch_path = ctx_path.clone();
            menu = menu.item(
                PopupMenuItem::new(if ctx_pinned {
                    "Unpin from Watch"
                } else {
                    "Pin to Watch"
                })
                .on_click(move |_, w, cx| {
                    svc_w.dispatch(AppCommand::ToggleWatchPath(watch_path.clone()), Some(w), cx);
                }),
            );
            let copy_path = ctx_path.clone();
            let copy_val = ctx_val.clone();
            menu.item(
                PopupMenuItem::new("Copy Field Path").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_path.clone()));
                }),
            )
            .item(PopupMenuItem::new("Copy Value").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_val.clone()));
            }))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::SessionId;
    use analyzer_core::{AnalysisSession, demo};

    #[test]
    fn inspector_reveal_is_scoped_repeatable_and_keeps_the_picked_byte() {
        let sample =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, sample);
        let mut reveal = InspectorReveal::default();
        let offset = tab.inspect_view.as_ref().unwrap().raw_bytes.len() / 2;
        let id = tab.select_byte_offset(offset).unwrap();
        let row = tab.visible_syntax_nodes().iter().position(|n| *n == id);
        let mut request = ScrollRequest {
            session_id: tab.id,
            seq: 1,
            target: ScrollTarget::SyntaxNode(id),
        };
        assert_eq!(reveal.update(&tab, row, Some(&request)), Some(offset));
        assert_eq!(reveal.update(&tab, row, Some(&request)), None);
        request.seq += 1;
        request.session_id = SessionId(2);
        assert_eq!(reveal.update(&tab, row, Some(&request)), None);
        request.session_id = tab.id;
        assert_eq!(reveal.update(&tab, row, Some(&request)), Some(offset));
        assert_eq!(reveal.update(&tab, row, None), None);
        tab.inspector_data_mode = InspectorDataMode::ForceHex;
        assert_eq!(reveal.update(&tab, row, None), Some(offset));
        tab.refresh_inspect_view();
        tab.select_byte_offset(offset);
        assert_eq!(reveal.update(&tab, row, None), Some(offset));

        let view = Arc::make_mut(tab.inspect_view.as_mut().unwrap());
        view.backing = ByteBacking::Http {
            transport_id: analyzer_core::TransportId(1),
            kind: analyzer_core::HttpPartKind::Body,
            bytes: view.raw_bytes.clone(),
        };
        assert_eq!(reveal.update(&tab, row, None), Some(offset));
        // Late packets in the same record leave the field and viewport alone.
        let previous = tab.inspect_view.clone();
        Arc::make_mut(tab.inspect_view.as_mut().unwrap());
        assert_eq!(reveal.update(&tab, row, None), None);
        drop(previous);
        tab.id = SessionId(2);
        assert_eq!(reveal.update(&tab, row, None), Some(offset));
    }
}
