use analyzer_app::{AppCommand, WorkspaceMode};
use analyzer_core::InputFormat;
use analyzer_live::LiveStatus;
use gpui::{
    Anchor, Context, EventEmitter, InteractiveElement as _, IntoElement, ParentElement, Render,
    StatefulInteractiveElement as _, Styled, Subscription, Window, assets::IconName, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    separator::Separator,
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
}

pub struct TopBar {
    services: AppServices,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TopBarEvent> for TopBar {}

impl TopBar {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            _subscriptions: vec![sub],
        }
    }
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let engine = &store.engine;
        let active_id = engine.active_tab;
        let mode = engine.mode;
        let live_bar_open = engine.live_bar_open;
        let can_close = engine.tabs.len() > 1;
        let can_back = engine.active_tab().navigation.history.can_back();
        let can_forward = engine.active_tab().navigation.history.can_forward();

        let tab_specs: Vec<(analyzer_app::SessionId, String, &'static str, usize)> = engine
            .tabs
            .iter()
            .map(|t| {
                (
                    t.id,
                    t.title.clone(),
                    format_badge(t.session.format),
                    t.session.summary.error_count,
                )
            })
            .collect();

        let following = engine.active_tab().live.following;
        let svc_follow = self.services.clone();
        let active_live_paused = engine.active_tab().live.paused;
        let live_status = store.active_live_status();
        let live_status_pill = live_status.as_ref().map(|s| match s {
            LiveStatus::Connecting => ("CONNECTING".to_owned(), colors::warn_amber()),
            LiveStatus::Streaming { frames, .. } => {
                (format!("LIVE · {frames}f"), colors::audio_emerald())
            }
            LiveStatus::Paused { frames, .. } => {
                (format!("PAUSED · {frames}f"), colors::warn_amber())
            }
            LiveStatus::Stopped { frames, .. } => {
                (format!("STOPPED · {frames}f"), colors::text_muted())
            }
            LiveStatus::Failed(err) => (format!("ERR: {err}"), colors::error_crimson()),
        });
        let live_is_running = live_status.is_some_and(|s| !s.is_terminal());

        let tabs =
            tab_specs
                .into_iter()
                .enumerate()
                .map(|(idx, (id, title, fmt_badge, err_count))| {
                    let is_active = id == active_id;
                    let svc_sel = self.services.clone();
                    let svc_close = self.services.clone();
                    div()
                        .id(("session-tab", idx))
                        .h(px(26.))
                        .px_2()
                        .rounded_md()
                        .bg(if is_active {
                            crate::theme::c(0x1e3a5f)
                        } else {
                            colors::bg_surface()
                        })
                        .border_1()
                        .border_color(if is_active {
                            colors::accent_blue()
                        } else {
                            colors::border()
                        })
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .cursor_pointer()
                        .on_click(move |_ev, window, cx| {
                            svc_sel.dispatch(AppCommand::SwitchTab(id), Some(window), cx);
                        })
                        .child(StatusBadge::new(fmt_badge).config())
                        .child(
                            div()
                                .max_w(px(220.))
                                .font_weight(if is_active {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(if is_active {
                                    colors::text_primary()
                                } else {
                                    colors::text_secondary()
                                })
                                .truncate()
                                .child(title),
                        )
                        .when(err_count > 0, |el| {
                            el.child(StatusBadge::new(format!("{err_count} err")).danger())
                        })
                        .when(can_close, |el| {
                            el.child(
                                Button::new(("close-tab", idx))
                                    .icon(IconName::X)
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .tooltip("Close tab")
                                    .on_click(move |_ev, window, cx| {
                                        cx.stop_propagation();
                                        svc_close.dispatch(
                                            AppCommand::CloseTab(id),
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                        })
                });

        let svc_back = self.services.clone();
        let svc_fwd = self.services.clone();
        let svc_open = self.services.clone();
        let svc_pause = self.services.clone();
        let svc_idr = self.services.clone();
        let svc_stop = self.services.clone();
        let svc_slice = self.services.clone();
        let svc_report = self.services.clone();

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
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(colors::accent_blue())
                            .child("YAMS"),
                    )
                    .child(Separator::vertical().h(px(16.)))
                    .child(
                        ButtonGroup::new("nav-history")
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
                    .child(div().flex().items_center().gap_1().children(tabs))
                    .child(
                        Button::new("open-file-btn")
                            .icon(IconName::FolderOpen)
                            .label("Open")
                            .xsmall()
                            .ghost()
                            .tooltip_with_action(
                                "Open media file",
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
                            .label("Live")
                            .xsmall()
                            .tooltip_with_action(
                                "Toggle live pull bar",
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
                    .items_center()
                    .gap_2()
                    .when_some(live_status_pill, |el, (pill_txt, pill_color)| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(StatusBadge::new(pill_txt).live(pill_color))
                                .when(live_is_running, |el| {
                                    el.child(
                                        ButtonGroup::new("live-controls")
                                            .xsmall()
                                            .outline()
                                            .child(
                                                Button::new("live-follow-btn")
                                                    .label(if following {
                                                        "Following"
                                                    } else {
                                                        "Follow"
                                                    })
                                                    .tooltip("Follow the latest frame")
                                                    .on_click(move |_, window, cx| {
                                                        svc_follow.dispatch(
                                                            AppCommand::SetLiveFollow(!following),
                                                            Some(window),
                                                            cx,
                                                        )
                                                    }),
                                            )
                                            .child(
                                                Button::new("live-pause-btn")
                                                    .icon(if active_live_paused {
                                                        IconName::Play
                                                    } else {
                                                        IconName::Pause
                                                    })
                                                    .tooltip(if active_live_paused {
                                                        "Resume live capture"
                                                    } else {
                                                        "Pause live capture"
                                                    })
                                                    .on_click(move |_ev, window, cx| {
                                                        svc_pause.dispatch(
                                                            AppCommand::ToggleLivePause,
                                                            Some(window),
                                                            cx,
                                                        );
                                                    }),
                                            )
                                            .child(
                                                Button::new("live-idr-btn")
                                                    .label("IDR")
                                                    .tooltip("Request keyframe")
                                                    .on_click(move |_ev, _w, cx| {
                                                        svc_idr.engine.update(cx, |s, cx| {
                                                            s.request_live_idr(cx);
                                                        });
                                                    }),
                                            )
                                            .child(
                                                Button::new("live-stop-btn")
                                                    .icon(IconName::Square)
                                                    .danger()
                                                    .tooltip("Stop capture")
                                                    .on_click(move |_ev, window, cx| {
                                                        svc_stop.dispatch(
                                                            AppCommand::StopLiveCapture,
                                                            Some(window),
                                                            cx,
                                                        );
                                                    }),
                                            ),
                                    )
                                }),
                        )
                    })
                    .child(
                        Button::new("cmd-palette-btn")
                            .icon(IconName::Command)
                            .label("⌘K")
                            .xsmall()
                            .ghost()
                            .tooltip("Command Palette (Cmd+K)")
                            .on_click(cx.listener(|_this, _ev, _w, cx| {
                                cx.emit(TopBarEvent::OpenCommandPalette);
                            })),
                    )
                    .child(
                        Button::new("top-export-menu")
                            .icon(IconName::Download)
                            .label("Export")
                            .dropdown_caret(true)
                            .xsmall()
                            .ghost()
                            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _w, _cx| {
                                let s1 = svc_slice.clone();
                                let s2 = svc_report.clone();
                                menu.item(
                                    PopupMenuItem::new("Export Media Slice…")
                                        .icon(IconName::Scissors)
                                        .on_click(move |_, w, cx| {
                                            s1.dispatch(
                                                AppCommand::RequestExportSlice,
                                                Some(w),
                                                cx,
                                            );
                                        }),
                                )
                                .item(
                                    PopupMenuItem::new("Doctor Report (JSON)…")
                                        .icon(IconName::FileText)
                                        .on_click(move |_, w, cx| {
                                            s2.dispatch(
                                                AppCommand::RequestExportReport,
                                                Some(w),
                                                cx,
                                            );
                                        }),
                                )
                            }),
                    )
                    .child(Separator::vertical().h(px(16.)))
                    .child(
                        ButtonGroup::new("mode-group")
                            .xsmall()
                            .child({
                                let btn = Button::new("mode-workbench")
                                    .label("Workbench")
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
                                    .label("Review")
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
