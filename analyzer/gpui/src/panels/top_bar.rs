use analyzer_app::{AppCommand, SessionId, SessionState, SyncLink, SyncMode, WorkspaceMode};
use analyzer_core::InputFormat;
use gpui::{
    Anchor, Context, EventEmitter, IntoElement, ParentElement, Pixels, Render, ScrollHandle,
    StatefulInteractiveElement as _, Styled, Subscription, Window, assets::IconName, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    separator::Separator,
    tab::{Tab, TabBar},
    tooltip::Tooltip,
};

use crate::{
    actions::{OpenFile, ToggleLiveBar, ToggleReviewMode},
    components::StatusBadge,
    stores::AppServices,
    theme::colors,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopBarEvent {
    ToggleLiveBar,
    ToggleMode,
    OpenCommandPalette,
    ShowProblems(SessionId),
}

pub struct TopBar {
    services: AppServices,
    tab_scroll: ScrollHandle,
    revealed: Option<(SessionId, usize, Pixels)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TopBarEvent> for TopBar {}

impl TopBar {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            tab_scroll: ScrollHandle::new(),
            revealed: None,
            _subscriptions: vec![sub],
        }
    }

    fn problem_count(tab: &SessionState, cx: &Context<Self>) -> Button {
        let id = tab.id;
        let total = tab.session.diagnostics.len();
        let errors = tab.session.summary.error_count;
        let warnings = tab.session.summary.warning_count;
        let info = total.saturating_sub(errors + warnings);
        let (bg, fg) = if errors > 0 {
            (colors::error_crimson_dim(), crate::theme::c(0xfca5a5))
        } else if warnings > 0 {
            (colors::warn_amber_dim(), colors::warn_amber())
        } else {
            (colors::accent_blue_dim(), colors::config_cyan())
        };
        Button::new(("tab-problems", id.0 as usize))
            .ghost()
            .compact()
            .xsmall()
            .px_0()
            .child(StatusBadge::custom(total.to_string(), bg, fg))
            .tooltip(format!(
                "Show problems · Errors {errors} · Warnings {warnings} · Info {info}"
            ))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(TopBarEvent::ShowProblems(id));
            }))
    }

    fn session_tabs(
        &mut self,
        width: Pixels,
        compact: bool,
        narrow: bool,
        cx: &Context<Self>,
    ) -> TabBar {
        let engine = &self.services.engine.read(cx).engine;
        let active_id = engine.active_tab;
        let can_close = engine.tabs.len() > 1;
        // Reveal on external switches and resize, never on every live snapshot.
        let selected = engine
            .tabs
            .iter()
            .position(|tab| tab.id == active_id)
            .unwrap_or_default();
        let reveal = (active_id, engine.tabs.len(), width);
        if self.revealed != Some(reveal) {
            self.tab_scroll.scroll_to_item(selected);
            self.revealed = Some(reveal);
        }
        let tabs = engine.tabs.iter().map(|tab| {
            let id = tab.id;
            let format = format_badge(tab.session.format);
            let role = match engine.secondary_tab {
                Some(_) if id == active_id => Some(("A", "Active timeline", colors::accent_blue())),
                Some(other) if id == other => {
                    Some(("B", "Reference · Click to swap", colors::config_cyan()))
                }
                _ => None,
            };
            let title = match role {
                Some((tag, info, _)) => format!("{tag} · {} · {info}", tab.title),
                None => tab.title.clone(),
            };
            let hint = format!("{title} · {format}");
            let switch = self.services.clone();
            let close = self.services.clone();
            let prefix = div()
                .flex()
                .items_center()
                .gap_1()
                .when_some(role, |el, (tag, _, color)| {
                    el.child(StatusBadge::custom(
                        tag,
                        color.opacity(0.20),
                        colors::text_primary(),
                    ))
                })
                .when(tab.live.is_live, |el| {
                    let color = if tab.live.paused {
                        colors::warn_amber()
                    } else {
                        colors::audio_emerald()
                    };
                    el.child(
                        gpui_kit::component::Icon::new(IconName::Radio)
                            .xsmall()
                            .text_color(color),
                    )
                })
                .when(!narrow && role.is_none() && !tab.live.is_live, |el| {
                    el.child(
                        div()
                            .text_size(px(10.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors::text_secondary())
                            .child(format),
                    )
                });
            let actions = div()
                .flex()
                .items_center()
                .gap_1()
                .when(!tab.session.diagnostics.is_empty(), |el| {
                    el.child(Self::problem_count(tab, cx))
                })
                .when(can_close, |el| {
                    el.child(
                        Button::new(("close-tab", id.0 as usize))
                            .icon(IconName::X)
                            .xsmall()
                            .ghost()
                            .compact()
                            .tooltip(format!("Close {}", tab.title))
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                close.dispatch(AppCommand::CloseTab(id), Some(window), cx);
                            }),
                    )
                });
            Tab::new()
                .label(tab.title.clone())
                .aria_label(title)
                .when(!narrow || role.is_some() || tab.live.is_live, |t| {
                    t.prefix(prefix)
                })
                .when(can_close || !tab.session.diagnostics.is_empty(), |t| {
                    t.suffix(actions)
                })
                .on_click(move |_, window, cx| {
                    switch.dispatch(AppCommand::SwitchTab(id), Some(window), cx)
                })
                .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
        });

        TabBar::new("session-tabs")
            .underline()
            .small()
            .min_w_0()
            .max_width(px(if compact { 175. } else { 270. }))
            .selected_index(selected)
            .track_scroll(&self.tab_scroll)
            .children(tabs)
    }
}

fn export_picker(services: AppServices, compact: bool) -> impl IntoElement {
    Button::new("top-export-menu")
        .icon(IconName::Download)
        .when(!compact, |btn| btn.label("Export").dropdown_caret(true))
        .tooltip("Choose a frame range or save a Doctor report")
        .xsmall()
        .ghost()
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _w, cx| {
            let slice = services.clone();
            let report = services.clone();
            let tab = services.engine.read(cx).active_tab();
            let available = super::export_dialog::available(tab);
            menu.item(
                PopupMenuItem::new(if available {
                    "Export frame range…"
                } else {
                    "No exportable media"
                })
                .icon(IconName::Scissors)
                .disabled(!available)
                .on_click(move |_, w, cx| {
                    slice.dispatch(AppCommand::RequestExportSlice, Some(w), cx);
                }),
            )
            .separator()
            .item(
                PopupMenuItem::new("Doctor Report (Markdown / JSON)…")
                    .icon(IconName::FileText)
                    .on_click(move |_, w, cx| {
                        report.dispatch(AppCommand::RequestExportReport, Some(w), cx);
                    }),
            )
        })
}

fn tab_picker(services: AppServices) -> impl IntoElement {
    Button::new("session-picker")
        .icon(IconName::ChevronDown)
        .xsmall()
        .ghost()
        .tooltip("Switch session")
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
            let engine = &services.engine.read(cx).engine;
            let mut menu = menu.scrollable(true);
            for (i, tab) in engine.tabs.iter().enumerate() {
                let id = tab.id;
                let svc = services.clone();
                menu = menu.item(
                    PopupMenuItem::new(format!("{}  {}", i + 1, tab.title))
                        .checked(id == engine.active_tab)
                        .on_click(move |_, window, cx| {
                            svc.dispatch(AppCommand::SwitchTab(id), Some(window), cx);
                        }),
                );
            }
            menu
        })
}

fn comparison_picker(services: AppServices, comparing: bool, compact: bool) -> impl IntoElement {
    Button::new("compare-picker")
        .label(if compact { "A/B" } else { "Compare tabs" })
        .xsmall()
        .dropdown_caret(true)
        .when(comparing, |btn| btn.primary())
        .when(!comparing, |btn| btn.ghost())
        .tooltip("View two tabs side by side · The reference follows the selected frame")
        .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, cx| {
            let engine = &services.engine.read(cx).engine;
            let mut menu = menu.scrollable(true).label("Choose a reference tab (B)");
            for (i, tab) in engine.tabs.iter().enumerate() {
                let id = tab.id;
                if id == engine.active_tab {
                    continue;
                }
                let svc = services.clone();
                menu = menu.item(
                    PopupMenuItem::new(format!("{}  {}", i + 1, tab.title))
                        .checked(engine.secondary_tab == Some(id))
                        .on_click(move |_, window, cx| {
                            let start = svc.engine.read(cx).engine.secondary_tab.is_none();
                            svc.dispatch(AppCommand::SetSecondaryTab(Some(id)), Some(window), cx);
                            if start {
                                svc.dispatch(
                                    AppCommand::SetSyncLink(SyncLink {
                                        mode: SyncMode::Pts,
                                        locked: true,
                                    }),
                                    Some(window),
                                    cx,
                                );
                            }
                        }),
                );
            }
            if engine.secondary_tab.is_some() {
                let svc = services.clone();
                menu = menu
                    .separator()
                    .item(
                        PopupMenuItem::new("Stop comparing").on_click(move |_, window, cx| {
                            svc.dispatch(AppCommand::SetSecondaryTab(None), Some(window), cx);
                        }),
                    );
            }
            menu
        })
}

fn format_badge(format: InputFormat) -> &'static str {
    match format {
        InputFormat::Flv => "FLV",
        InputFormat::AnnexBH264 => "H264",
        InputFormat::AnnexBHevc => "HEVC",
        InputFormat::Ivf => "IVF",
        InputFormat::Av1Obu => "AV1",
        InputFormat::AacAdts => "ADTS",
        InputFormat::Pcap => "PCAP",
        InputFormat::PcapNg => "PCAPNG",
        InputFormat::Rtsp => "RTSP",
        InputFormat::Sdp => "SDP",
        InputFormat::Unknown => "RAW",
    }
}

impl Render for TopBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = window.viewport_size().width;
        let compact = width < px(940.);
        let narrow = width < px(760.);
        let sessions = self.session_tabs(width, compact, narrow, cx);
        let store = self.services.engine.read(cx);
        let engine = &store.engine;
        let mode = engine.mode;
        let live_bar_open = engine.live_bar_open;
        let can_close = engine.tabs.len() > 1;
        let can_back = engine.active_tab().navigation.history.can_back();
        let can_forward = engine.active_tab().navigation.history.can_forward();

        let svc_back = self.services.clone();
        let svc_fwd = self.services.clone();
        let svc_open = self.services.clone();

        div()
            .h(px(38.))
            .w_full()
            .px_3()
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .when(narrow, |el| el.px_1().gap_1())
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .when(narrow, |el| el.gap_1())
                    .when(!narrow, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(colors::accent_blue())
                                .child("YAMS"),
                        )
                        .child(Separator::vertical().h(px(16.)))
                    })
                    .child(
                        ButtonGroup::new("nav-history")
                            .flex_none()
                            .xsmall()
                            .ghost()
                            .compact()
                            .child(
                                Button::new("nav-back-btn")
                                    .icon(IconName::ChevronLeft)
                                    .tooltip("Back")
                                    .disabled(!can_back)
                                    .on_click(move |_ev, window, cx| {
                                        svc_back.dispatch(
                                            AppCommand::NavigateBack,
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                Button::new("nav-fwd-btn")
                                    .icon(IconName::ChevronRight)
                                    .tooltip("Forward")
                                    .disabled(!can_forward)
                                    .on_click(move |_ev, window, cx| {
                                        svc_fwd.dispatch(
                                            AppCommand::NavigateForward,
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            ),
                    )
                    .child(sessions)
                    .when(can_close, |el| {
                        el.child(tab_picker(self.services.clone()))
                            .child(comparison_picker(
                                self.services.clone(),
                                engine.secondary_tab.is_some(),
                                compact,
                            ))
                    })
                    .child(
                        Button::new("open-file-btn")
                            .icon(IconName::FolderOpen)
                            .when(!compact, |btn| btn.label("Open"))
                            .xsmall()
                            .ghost()
                            .tooltip_with_action(
                                "Open media files · Compare two open sessions",
                                &OpenFile,
                                Some("AnalyzerWorkbench"),
                            )
                            .on_click(move |_ev, window, cx| {
                                svc_open.dispatch(
                                    AppCommand::RequestOpenFileDialog,
                                    Some(window),
                                    cx,
                                );
                            }),
                    )
                    .child({
                        let btn = Button::new("live-pull-btn")
                            .icon(IconName::Radio)
                            .when(!compact, |btn| btn.label("Live"))
                            .xsmall()
                            .tooltip_with_action(
                                "Open a new live stream",
                                &ToggleLiveBar,
                                Some("AnalyzerWorkbench"),
                            )
                            .on_click(cx.listener(|_this, _ev, _window, cx| {
                                cx.emit(TopBarEvent::ToggleLiveBar);
                            }));
                        if live_bar_open {
                            btn.primary()
                        } else {
                            btn.ghost()
                        }
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .when(narrow, |el| el.gap_1())
                    .child(
                        Button::new("cmd-palette-btn")
                            .label("⌘K")
                            .xsmall()
                            .ghost()
                            .tooltip("Command Palette (Cmd+K)")
                            .on_click(cx.listener(|_this, _ev, _w, cx| {
                                cx.emit(TopBarEvent::OpenCommandPalette);
                            })),
                    )
                    .child(export_picker(self.services.clone(), compact))
                    .child(Separator::vertical().h(px(16.)))
                    .child(
                        ButtonGroup::new("mode-group")
                            .xsmall()
                            .child({
                                let btn = Button::new("mode-workbench")
                                    .when(!compact, |btn| btn.label("Workbench"))
                                    .when(compact, |btn| btn.icon(IconName::PanelBottom))
                                    .selected(mode == WorkspaceMode::Workbench)
                                    .tooltip_with_action(
                                        "Full workbench with inspector",
                                        &ToggleReviewMode,
                                        Some("AnalyzerWorkbench"),
                                    )
                                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                        if mode != WorkspaceMode::Workbench {
                                            cx.emit(TopBarEvent::ToggleMode);
                                        }
                                    }));
                                if mode == WorkspaceMode::Workbench {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            })
                            .child({
                                let btn = Button::new("mode-review")
                                    .when(!compact, |btn| btn.label("Review"))
                                    .when(compact, |btn| btn.icon(IconName::Monitor))
                                    .selected(mode == WorkspaceMode::Review)
                                    .tooltip_with_action(
                                        "Review mode (hide bottom dock)",
                                        &ToggleReviewMode,
                                        Some("AnalyzerWorkbench"),
                                    )
                                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                                        if mode != WorkspaceMode::Review {
                                            cx.emit(TopBarEvent::ToggleMode);
                                        }
                                    }));
                                if mode == WorkspaceMode::Review {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            }),
                    ),
            )
    }
}
