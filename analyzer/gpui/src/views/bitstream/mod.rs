mod byte_pane;
mod path;
mod problems;
mod syntax_row;
mod syntax_tree;
use syntax_row::render_syntax_row;

use std::sync::{Arc, Weak};

use analyzer_app::{
    AppCommand, ByteDomain, InspectorDataMode, InspectorTab, ScrollRequest, ScrollTarget,
    SessionState, SyntaxRow, actions_for_syntax_node,
};
use analyzer_core::{ByteBacking, DiagnosticSeverity, EntityAnchor, InspectView, PayloadKind};
use gpui::{
    App, ClipboardItem, Context, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, ScrollStrategy, StatefulInteractiveElement, Styled,
    Subscription, UniformListScrollHandle, Window, assets::IconName, div, prelude::FluentBuilder,
    px,
};
use gpui_kit::component::{
    ElementExt as _, Icon, Sizable as _,
    breadcrumb::{Breadcrumb, BreadcrumbItem},
    button::{Button, ButtonVariants as _},
    menu::{ContextMenuExt as _, PopupMenuItem},
    resizable::{h_resizable, resizable_panel, v_resizable},
    theme::ActiveTheme as _,
    tooltip::Tooltip,
};
use rust_i18n::t;
use wire_codec::{FieldRole, NodeId, NodeStatus, SyntaxNode, SyntaxValue};

use crate::{
    components::{KeyValueRow, action, divider, icon_button, toggle, tool, workspace::toolbar},
    design::colors,
    presenters::{InspectorRenderContext, PresenterRegistry},
    stores::AppServices,
};

type SplitStates = [gpui::Entity<gpui_kit::component::resizable::ResizableState>; 2];

struct ComparedField {
    session: analyzer_app::SessionId,
    view: Weak<InspectView>,
    node: NodeId,
    result: Option<analyzer_app::session_state::FieldComparison>,
    _task: gpui::Task<()>,
}

impl ComparedField {
    fn matches(&self, tab: &SessionState) -> bool {
        self.session == tab.id
            && tab.selection.selected_node_id == Some(self.node)
            && tab.analysis_view == analyzer_app::AnalysisView::Bitstream
            && tab.inspector_tab == InspectorTab::SyntaxHex
            && tab
                .inspect_view
                .as_ref()
                .is_some_and(|view| self.view.ptr_eq(&Arc::downgrade(view)))
    }
}

pub struct BitstreamView {
    comparison: Option<ComparedField>,
    services: AppServices,
    hex_scroll_handle: UniformListScrollHandle,
    problem_scroll: crate::components::slots::RowScroll,
    problem_target: Option<(
        analyzer_app::SessionId,
        Option<analyzer_core::DiagnosticGroupKey>,
        Option<analyzer_core::DiagnosticId>,
    )>,
    tree_scroll: UniformListScrollHandle,
    text_scroll: ScrollHandle,
    path_scroll: ScrollHandle,
    reveal: InspectorReveal,
    stacked: bool,
    compact: bool,
    inline_bits: bool,
    hex_height: gpui::Pixels,
    hex_layout: HexLayout,
    tree_width: gpui::Pixels,
    area_width: gpui::Pixels,
    focus_handle: FocusHandle,
    pub(crate) hex_focus: FocusHandle,
    splits: SplitStates,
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
    domain: Option<ByteDomain>,
    consumed_seq: u64,
    row_height: Option<gpui::Pixels>,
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
            ByteBacking::Transport { transport_id, .. } => Some((tab.id, transport_id)),
            _ => None,
        };
        let changed = if http_record.is_some() {
            self.http_record != http_record
        } else {
            !self.view.ptr_eq(&view_id)
        };
        let row_height = Some(crate::design::metrics().row);
        let changed = changed
            || self.row_height != row_height
            || self.row != row
            || self.node != node
            || self.byte != byte
            || self.domain != tab.byte_domain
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
            domain: tab.byte_domain,
            row_height,
            consumed_seq: explicit.map_or(self.consumed_seq, |r| r.seq),
        };
        let start = view.tree.get(node?)?.span.byte_range().start;
        let last_byte = view.raw_bytes.len().checked_sub(1)?;
        Some(byte.unwrap_or(start).min(last_byte))
    }
}

impl Focusable for BitstreamView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BitstreamView {
    pub fn new(services: AppServices, splits: SplitStates, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |this, engine, cx| {
            if this.comparison.as_ref().is_some_and(|job| {
                !engine
                    .read(cx)
                    .engine
                    .try_active_tab()
                    .is_some_and(|tab| job.matches(tab))
            }) {
                this.comparison = None;
            }
            cx.notify();
        });
        Self {
            comparison: None,
            services,
            hex_scroll_handle: UniformListScrollHandle::new(),
            problem_scroll: Default::default(),
            problem_target: None,
            tree_scroll: UniformListScrollHandle::new(),
            text_scroll: ScrollHandle::new(),
            path_scroll: ScrollHandle::new(),
            reveal: InspectorReveal::default(),
            stacked: false,
            compact: false,
            inline_bits: false,
            hex_height: px(0.),
            hex_layout: HexLayout::for_width(px(512.)),
            tree_width: px(520.),
            area_width: px(0.),
            focus_handle: cx.focus_handle(),
            hex_focus: cx.focus_handle(),
            splits,
            _subscriptions: vec![sub],
        }
    }

    pub(crate) fn reset_layout(&mut self, cx: &mut Context<Self>) {
        for split in &self.splits {
            split.update(cx, |state, _| *state = Default::default());
        }
        self.reveal = InspectorReveal::default();
        cx.notify();
    }

    pub(crate) fn bytes_per_row(&self) -> isize {
        self.hex_layout.columns as isize
    }

    fn heading(&self, tab: &SessionState, inspecting: bool) -> gpui::Stateful<gpui::Div> {
        let count = tab.session.diagnostics.len();
        let problems = tab.inspector_tab == InspectorTab::Problems;
        let target = if problems {
            InspectorTab::SyntaxHex
        } else {
            InspectorTab::Problems
        };
        let svc = self.services.clone();
        let mut bar = toolbar("bitstream-tools");
        if problems {
            let visible_ids = tab.problem_list();
            let visible_count = visible_ids.len();
            let actionable = tab.session.summary.actionable_count();
            let infos = tab.session.summary.info_count;
            let heading = if let Some(group) = tab.active_problem_group() {
                t!(
                    "bitstream_group_filter",
                    code = group.code.as_str(),
                    count = visible_count
                )
                .into_owned()
            } else if actionable == 0 && infos > 0 {
                t!("bitstream_notes_count", count = visible_count).into_owned()
            } else if actionable > 0 && infos > 0 {
                t!("bitstream_diagnostics_count", count = visible_count).into_owned()
            } else {
                t!("bitstream_issue_count", count = visible_count).into_owned()
            };
            bar = bar
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(heading))
                .when(tab.problem_group_filter.is_some(), |el| {
                    let clear = self.services.clone();
                    el.child(
                        tool("problem-group-clear")
                            .label(t!("bitstream_show_all_diagnostics", count = count).into_owned())
                            .on_click(move |_, w, cx| {
                                clear.dispatch(AppCommand::ClearProblemGroupFilter, Some(w), cx)
                            }),
                    )
                })
                .when_some(
                    tab.selection
                        .selected_issue
                        .and_then(|id| visible_ids.iter().position(|&item| item == id)),
                    |el, pos| el.child(format!("{} / {visible_count}", pos + 1)),
                )
                .when(visible_count > 0, |el| {
                    el.children([false, true].map(|forward| {
                        let svc = self.services.clone();
                        let (icon, label) = if forward {
                            (IconName::ChevronDown, t!("bitstream_next_issue"))
                        } else {
                            (IconName::ChevronUp, t!("bitstream_prev_issue"))
                        };
                        icon_button(("problem-step", usize::from(forward)), icon, label).on_click(
                            move |_, w, cx| {
                                svc.dispatch(AppCommand::StepProblem { forward }, Some(w), cx)
                            },
                        )
                    }))
                });
        } else if tab.inspect_view.is_some() {
            bar = bar.child(
                div()
                    .flex_none()
                    .text_color(colors::text_secondary())
                    .child(t!("bitstream_layers")),
            );
            if tab.syntax_scope.path_only {
                let mut scope = tab.syntax_scope;
                scope.path_only = false;
                let back = self.services.clone();
                bar = bar.child(
                    tool("exit-path-view")
                        .icon(IconName::ArrowLeft)
                        .label(t!("bitstream_restore_tree"))
                        .tooltip(t!("bitstream_restore_layers"))
                        .on_click(move |_, w, cx| {
                            back.dispatch(AppCommand::SetSyntaxScope(scope), Some(w), cx)
                        }),
                );
            } else {
                bar = bar.child(crate::widgets::layers::controls(
                    &self.services,
                    tab.syntax_scope,
                    tab.syntax_layers(),
                ));
            }
            if !inspecting && tab.unit_focus_byte().is_some() {
                let engine = self.services.engine.clone();
                bar = bar.child(
                    tool("focus-unit-syntax")
                        .icon(IconName::Binary)
                        .label(t!("bitstream_unit_focus"))
                        .tooltip(t!("bitstream_unit_focus_tip"))
                        .on_click(move |_, _, cx| {
                            engine.update(cx, |store, cx| store.focus_unit_syntax(cx))
                        }),
                );
            }
            let detail = tab.detailed_unit().is_some();
            if inspecting
                || detail
                || tab
                    .syntax_unit()
                    .and_then(|id| crate::playback().unit_inspector(&tab.session, id))
                    .is_some()
            {
                let engine = self.services.engine.clone();
                let (icon, label, tip) = if inspecting {
                    (
                        IconName::X,
                        t!("bitstream_unit_cancel"),
                        t!("bitstream_unit_cancel_tip"),
                    )
                } else if detail {
                    (
                        IconName::ArrowLeft,
                        t!("bitstream_unit_back"),
                        t!("bitstream_unit_back_tip"),
                    )
                } else {
                    (
                        IconName::Binary,
                        t!("bitstream_unit_inspect"),
                        t!("bitstream_unit_inspect_tip"),
                    )
                };
                bar = bar.child(
                    tool("unit-syntax")
                        .icon(icon)
                        .label(label)
                        .tooltip(tip)
                        .on_click(move |_, _, cx| {
                            engine.update(cx, |store, cx| store.toggle_unit_syntax(cx))
                        }),
                );
            }
            if tab.can_map_record() {
                bar = bar
                    .child(divider())
                    .child(crate::widgets::record_map::toggle(&self.services, tab));
            }
            if let Some(frame) = tab.inspected_frame()
                && let Some(f) = tab.session.frame(frame)
            {
                let view = match f.kind {
                    analyzer_core::FrameKind::Audio => Some((
                        analyzer_app::AnalysisView::Audio,
                        IconName::AudioLines,
                        t!("bitstream_audio"),
                    )),
                    analyzer_core::FrameKind::VideoKey | analyzer_core::FrameKind::VideoDelta => {
                        Some((
                            analyzer_app::AnalysisView::Video,
                            IconName::Film,
                            t!("bitstream_video"),
                        ))
                    }
                    _ => None,
                };
                if let Some((view, icon, label)) = view {
                    let jump = self.services.clone();
                    bar = bar.child(
                        tool("inspect-media")
                            .icon(icon)
                            .label(label)
                            .tooltip(t!("bitstream_decode", record = frame.0).into_owned())
                            .on_click(move |_, w, cx| {
                                jump.dispatch(
                                    AppCommand::OpenInView {
                                        view,
                                        anchor: EntityAnchor::Frame(frame),
                                    },
                                    Some(w),
                                    cx,
                                )
                            }),
                    );
                }
            }
        }
        bar.child(div().flex_1())
            .when(!problems, |el| {
                el.when_some(tab.inspected_frame(), |el, frame| {
                    el.child(
                        div()
                            .flex_none()
                            .text_color(colors::text_secondary())
                            .child(
                                t!(
                                    "bitstream_record",
                                    record = frame.0,
                                    bytes = tab.session.frame_byte_len(frame)
                                )
                                .into_owned(),
                            ),
                    )
                })
            })
            .child({
                let (icon, label) = if problems {
                    (IconName::ArrowLeft, t!("bitstream_return").into_owned())
                } else {
                    diagnostics_button_content(
                        tab.session.summary.actionable_count(),
                        tab.session.summary.info_count,
                    )
                };
                action("inspector-mode")
                    .outline()
                    .icon(icon)
                    .label(label)
                    .on_click(move |_, w, cx| {
                        svc.dispatch(AppCommand::SetInspectorTab(target), Some(w), cx)
                    })
            })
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

        let (breadcrumb, byte_map) = {
            let tab = self.services.engine.read(cx).active_tab();
            let map = tab
                .record_map_open
                .then(|| tab.record_map())
                .flatten()
                .map(|map| {
                    div()
                        .flex_none()
                        .px_2()
                        .w_full()
                        .bg(colors::bg_panel())
                        .border_b_1()
                        .border_color(colors::border())
                        .child(crate::widgets::record_map::render(
                            &self.services,
                            tab,
                            &map,
                            f32::from(self.area_width)
                                / crate::design::current().text_size.factor(),
                        ))
                });
            (self.render_breadcrumb_bar(tab).into_any_element(), map)
        };
        // In a short pane the byte map takes the place of the path and
        // watch strip. Keep its toggle in the toolbar so returning to the
        // field and pins always takes a single action.
        let show_details = !self.compact || byte_map.is_none();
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
                .child(inspect_error.unwrap_or_else(|| t!("bitstream_empty").into_owned()))
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("field-context")
                    .w_full()
                    .min_h_0()
                    .flex_shrink_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .when(show_details, |el| el.child(breadcrumb))
                    .children(byte_map)
                    .when(show_details, |el| el.children(sticky_watch)),
            )
            .child(inspect_body)
    }
}

/// A 16-byte hex line needs about 460 points before its ASCII column.
/// Give the syntax tree at least as much space for deep names and offsets.
/// A short viewport cannot fit two stacked scroll regions.
#[derive(Clone, Copy, PartialEq, Eq)]
struct HexLayout {
    columns: usize,
    ascii: bool,
}

impl HexLayout {
    fn for_width(width: gpui::Pixels) -> Self {
        let width = width / crate::design::current().text_size.factor();
        let (columns, ascii) = if width >= px(604.) {
            (16, true)
        } else if width >= px(476.) {
            (16, false)
        } else if width >= px(358.) {
            (8, true)
        } else if width >= px(294.) {
            (8, false)
        } else {
            (4, width >= px(240.))
        };
        Self { columns, ascii }
    }
}

fn stack_inspector(width: gpui::Pixels, height: gpui::Pixels) -> bool {
    stack_at_row_height(width, height, crate::design::metrics().row)
}

fn stack_at_row_height(width: gpui::Pixels, height: gpui::Pixels, row: gpui::Pixels) -> bool {
    // Reserve both toolbars, the breadcrumb, pinned fields and the byte
    // legend. At larger font sizes a fixed breakpoint left one row per pane.
    let rows = if width < px(530.) { 5. } else { 8. };
    width > px(0.) && width < px(960.) && height >= px(208.) + row * rows
}

impl Render for BitstreamView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.services.engine.read(cx).active_tab().analysis_view
            == analyzer_app::AnalysisView::Timing
        {
            return self.timing_outline(window, cx).into_any_element();
        }
        let tab = self.services.engine.read(cx).active_tab();
        let active_tab = tab.inspector_tab;
        let show_map = tab.can_map_record() && tab.record_map_open;
        let bar = self.heading(tab, self.services.engine.read(cx).inspecting_unit());
        let area_width = self.area_width;
        let stacked = self.stacked;
        let compact = self.compact;
        let panel = cx.entity().downgrade();
        div()
            .size_full()
            .on_prepaint(move |bounds, window, _| {
                let metrics = crate::design::metrics();
                let height = bounds.size.height
                    - if show_map {
                        metrics.toolbar * 2.5
                    } else {
                        px(0.)
                    };
                let vertical = stack_inspector(bounds.size.width, height);
                let short = height < px(206.) + metrics.row * 5.;
                let width = bounds.size.width;
                if stacked != vertical || compact != short || area_width != width {
                    // Re-center once after reflow, using the new list heights.
                    // A normal repaint must leave manual scrolling alone.
                    window.on_next_frame(move |_, cx| {
                        let _ = panel.update(cx, |panel, cx| {
                            panel.area_width = width;
                            if panel.stacked != vertical || panel.compact != short {
                                panel.stacked = vertical;
                                panel.compact = short;
                                panel.reveal = InspectorReveal::default();
                            }
                            cx.notify();
                        });
                    });
                }
            })
            .min_w(px(300.))
            .bg(colors::bg_panel())
            .flex()
            .flex_col()
            .child(bar)
            .child(match active_tab {
                InspectorTab::SyntaxHex => {
                    self.render_syntax_and_hex(window, cx).into_any_element()
                }
                InspectorTab::Problems => {
                    self.reveal = InspectorReveal::default();
                    self.render_problems_tab(cx).into_any_element()
                }
            })
            .into_any_element()
    }
}

fn diagnostics_button_content(actionable: usize, infos: usize) -> (IconName, String) {
    if actionable == 0 && infos > 0 {
        (
            IconName::Info,
            t!("bitstream_notes_button", count = infos).into_owned(),
        )
    } else if actionable > 0 && infos > 0 {
        (
            IconName::CircleAlert,
            t!(
                "bitstream_diagnostics_button",
                count = actionable,
                notes = infos
            )
            .into_owned(),
        )
    } else if actionable > 0 {
        (
            IconName::CircleAlert,
            t!("bitstream_issues", count = actionable).into_owned(),
        )
    } else {
        (
            IconName::ListChecks,
            t!("bitstream_diagnostics_zero").into_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::SessionId;
    use analyzer_inputs::demo;

    #[test]
    fn hex_reflows_both_columns_before_they_clip() {
        for (width, cols, ascii) in [
            (226., 4, false),
            (266., 4, true),
            (326., 8, false),
            (420., 8, true),
            (545., 16, false),
            (620., 16, true),
        ] {
            let layout = HexLayout::for_width(px(width));
            assert_eq!((layout.columns, layout.ascii), (cols, ascii));
        }
    }

    #[test]
    fn inspector_stacks_for_narrow_panes_but_keeps_a_short_viewport_horizontal() {
        assert!(stack_inspector(px(720.), px(480.)));
        assert!(stack_inspector(px(505.), px(700.)));
        assert!(!stack_inspector(px(960.), px(480.)));
        assert!(!stack_inspector(px(720.), px(300.)));
        assert!(!stack_at_row_height(px(780.), px(435.), px(42.)));
        assert!(stack_at_row_height(px(780.), px(560.), px(42.)));
        assert!(stack_at_row_height(px(480.), px(450.), px(42.)));
    }

    #[test]
    fn inspector_reveal_is_scoped_repeatable_and_keeps_the_picked_byte() {
        let sample =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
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
        view.backing = ByteBacking::Transport {
            transport_id: analyzer_core::TransportId(1),
            kind: analyzer_inputs::HttpPartKind::Body.wire(),
            bytes: view.raw_bytes.clone(),
        };
        assert_eq!(reveal.update(&tab, row, None), Some(offset));
        // A density or text-size change moves the pixel offset of the selected row.
        reveal.row_height = Some(px(12.));
        assert_eq!(reveal.update(&tab, row, None), Some(offset));
        assert_eq!(reveal.update(&tab, row, None), None);
        // Late packets in the same record leave the field and viewport alone.
        let previous = tab.inspect_view.clone();
        Arc::make_mut(tab.inspect_view.as_mut().unwrap());
        assert_eq!(reveal.update(&tab, row, None), None);
        drop(previous);
        tab.id = SessionId(2);
        assert_eq!(reveal.update(&tab, row, None), Some(offset));
    }

    #[test]
    fn diagnostics_button_distinguishes_info_notes_from_issues() {
        let (icon, label) = diagnostics_button_content(0, 65);
        assert!(matches!(icon, IconName::Info));
        assert_eq!(label, "Notes 65");

        let (icon, label) = diagnostics_button_content(2, 65);
        assert!(matches!(icon, IconName::CircleAlert));
        assert_eq!(label, "Issues 2 (+65)");

        let (icon, label) = diagnostics_button_content(3, 0);
        assert!(matches!(icon, IconName::CircleAlert));
        assert_eq!(label, "Issues 3");

        let (icon, label) = diagnostics_button_content(0, 0);
        assert!(matches!(icon, IconName::ListChecks));
        assert_eq!(label, "Diagnostics 0");
    }
}
