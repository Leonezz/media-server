use analyzer_app::{AppCommand, WorkspaceMode};
use analyzer_core::InputFormat;
use analyzer_live::LiveStatus;
use gpui::{
    Context, EventEmitter, IntoElement, ParentElement, Render, Styled, Subscription, Window, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    tab::{Tab, TabBar},
};

use crate::{components::StatusBadge, stores::AppServices, theme::colors};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopBarEvent {
    ToggleLiveBar,
    ToggleMode,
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
        let active_idx = engine.active_tab;
        let mode = engine.mode;
        let live_bar_open = engine.live_bar_open;
        let can_close = engine.tabs.len() > 1;
        let can_back = engine.active_tab().nav_history.can_back();
        let can_forward = engine.active_tab().nav_history.can_forward();

        let tab_specs: Vec<(String, &'static str, usize)> = engine
            .tabs
            .iter()
            .map(|t| {
                (
                    t.title.clone(),
                    format_badge(t.session.format),
                    t.session.summary.error_count,
                )
            })
            .collect();

        let active_live_paused = engine.active_tab().live_paused;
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

        let tabs = tab_specs
            .into_iter()
            .enumerate()
            .map(|(idx, (title, fmt_badge, err_count))| {
                let svc_sel = self.services.clone();
                let svc_close = self.services.clone();
                Tab::new()
                    .prefix(StatusBadge::new(fmt_badge).config())
                    .label(title)
                    .when(err_count > 0 || can_close, |tab| {
                        tab.suffix(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .when(err_count > 0, |el| {
                                    el.child(StatusBadge::new(format!("{err_count} err")).danger())
                                })
                                .when(can_close, |el| {
                                    el.child(
                                        Button::new(("close-tab", idx))
                                            .label("×")
                                            .xsmall()
                                            .ghost()
                                            .compact()
                                            .on_click(move |_ev, window, cx| {
                                                cx.stop_propagation();
                                                svc_close.dispatch(
                                                    AppCommand::CloseTab(idx),
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    )
                                }),
                        )
                    })
                    .on_click(move |_ev, window, cx| {
                        svc_sel.dispatch(AppCommand::SwitchTab(idx), Some(window), cx);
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
                            .child("YAMS ANALYZER"),
                    )
                    .child(
                        Button::new("nav-back-btn")
                            .label("◀")
                            .xsmall()
                            .ghost()
                            .compact()
                            .disabled(!can_back)
                            .on_click(move |_ev, window, cx| {
                                svc_back.dispatch(AppCommand::NavigateBack, Some(window), cx);
                            }),
                    )
                    .child(
                        Button::new("nav-fwd-btn")
                            .label("▶")
                            .xsmall()
                            .ghost()
                            .compact()
                            .disabled(!can_forward)
                            .on_click(move |_ev, window, cx| {
                                svc_fwd.dispatch(AppCommand::NavigateForward, Some(window), cx);
                            }),
                    )
                    .child(
                        TabBar::new("session-tabs")
                            .pill()
                            .xsmall()
                            .selected_index(active_idx)
                            .children(tabs),
                    )
                    .child(
                        Button::new("open-file-btn")
                            .label("+ Open (Cmd+O)")
                            .xsmall()
                            .outline()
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
                            .label("Live Pull (Cmd+L)")
                            .xsmall()
                            .on_click(cx.listener(|_this, _ev, _window, cx| {
                                cx.emit(TopBarEvent::ToggleLiveBar);
                            }));
                        if live_bar_open {
                            btn.primary()
                        } else {
                            btn.outline()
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
                                        Button::new("live-pause-btn")
                                            .label(if active_live_paused {
                                                "Resume"
                                            } else {
                                                "Pause"
                                            })
                                            .xsmall()
                                            .outline()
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
                                            .label("Req IDR")
                                            .xsmall()
                                            .outline()
                                            .on_click(move |_ev, _w, cx| {
                                                svc_idr.engine.update(cx, |s, cx| {
                                                    s.request_live_idr(cx);
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("live-stop-btn")
                                            .label("Stop")
                                            .xsmall()
                                            .danger()
                                            .on_click(move |_ev, window, cx| {
                                                svc_stop.dispatch(
                                                    AppCommand::StopLiveCapture,
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    )
                                }),
                        )
                    })
                    .child(
                        Button::new("top-export-slice")
                            .label("Export Slice")
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, window, cx| {
                                svc_slice.dispatch(
                                    AppCommand::RequestExportSlice,
                                    Some(window),
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new("top-export-report")
                            .label("Report")
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, window, cx| {
                                svc_report.dispatch(
                                    AppCommand::RequestExportReport,
                                    Some(window),
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new("mode-toggle")
                            .label(match mode {
                                WorkspaceMode::Workbench => "Mode: Workbench (Tab)",
                                WorkspaceMode::Review => "Mode: Review (Tab)",
                            })
                            .xsmall()
                            .outline()
                            .on_click(cx.listener(|_this, _ev, _w, cx| {
                                cx.emit(TopBarEvent::ToggleMode);
                            })),
                    ),
            )
    }
}
