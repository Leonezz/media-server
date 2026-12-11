use analyzer_core::InputFormat;
use analyzer_live::LiveStatus;
use gpui::{
    Context, Entity, EventEmitter, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    tab::{Tab, TabBar},
};

use crate::{
    components::StatusBadge,
    state::{CanvasInteractionState, WorkspaceMode, WorkspaceState},
    theme::colors,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopBarEvent {
    ToggleLiveBar,
    ToggleMode,
}

pub struct TopBar {
    store: Entity<WorkspaceState>,
    interaction: Entity<CanvasInteractionState>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TopBarEvent> for TopBar {}

impl TopBar {
    pub fn new(
        store: Entity<WorkspaceState>,
        interaction: Entity<CanvasInteractionState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
            interaction,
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
        let store_ref = self.store.read(cx);
        let active_idx = store_ref.active_tab;
        let mode = store_ref.mode;
        let live_bar_open = store_ref.live_bar_open;
        let can_close = store_ref.tabs.len() > 1;

        let tab_specs: Vec<(String, &'static str, usize)> = store_ref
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

        let active_live = store_ref
            .tabs
            .get(active_idx)
            .and_then(|t| t.live_handle.as_ref());
        let active_live_paused = store_ref
            .tabs
            .get(active_idx)
            .is_some_and(|t| t.live_paused);
        let live_status_pill = active_live.map(|h| match h.status() {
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
        let live_is_running = active_live.is_some_and(|h| !h.status().is_terminal());

        let tabs = tab_specs
            .into_iter()
            .enumerate()
            .map(|(idx, (title, fmt_badge, err_count))| {
                let store_select = self.store.clone();
                let store_close = self.store.clone();
                let inter_select = self.interaction.clone();
                let inter_close = self.interaction.clone();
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
                                                let ch = inter_close.read(cx).channel_view;
                                                store_close.update(cx, |s, cx| {
                                                    s.close_tab(idx, ch, Some(window));
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                }),
                        )
                    })
                    .on_click(move |_ev, window, cx| {
                        let ch = inter_select.read(cx).channel_view;
                        store_select.update(cx, |s, cx| {
                            s.switch_tab(idx, ch, Some(window));
                            cx.notify();
                        });
                    })
            });

        let store_open = self.store.clone();
        let inter_open = self.interaction.clone();
        let store_pause = self.store.clone();
        let store_idr = self.store.clone();
        let store_stop = self.store.clone();
        let store_slice = self.store.clone();
        let store_report = self.store.clone();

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
                            .on_click(move |_ev, _window, cx| {
                                let ch = inter_open.read(cx).channel_view;
                                store_open.update(cx, |s, cx| s.prompt_open_file(ch, cx));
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
                                            .on_click(move |_ev, _w, cx| {
                                                store_pause.update(cx, |s, cx| {
                                                    s.toggle_live_pause();
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("live-idr-btn")
                                            .label("Req IDR")
                                            .xsmall()
                                            .outline()
                                            .on_click(move |_ev, _w, cx| {
                                                store_idr.update(cx, |s, cx| {
                                                    s.request_live_idr();
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .child(
                                        Button::new("live-stop-btn")
                                            .label("Stop")
                                            .xsmall()
                                            .danger()
                                            .on_click(move |_ev, _w, cx| {
                                                store_stop.update(cx, |s, cx| {
                                                    s.stop_live_capture();
                                                    cx.notify();
                                                });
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
                            .on_click(move |_ev, _w, cx| {
                                store_slice.update(cx, |s, cx| s.prompt_export_slice(cx));
                            }),
                    )
                    .child(
                        Button::new("top-export-report")
                            .label("Report")
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _w, cx| {
                                store_report.update(cx, |s, cx| s.prompt_export_report(cx));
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
