use analyzer_core::{AnalysisSession, FilterMode, InputFormat};
use analyzer_decode::ChannelView;
use gpui::{
    Context, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    actions::{
        ClearSelection, NextFrame, NextKeyframe, NextProblem, PrevFrame, PrevKeyframe, PrevProblem,
        Quit, SelectChannelRgb, SelectChannelU, SelectChannelV, SelectChannelY, ToggleFilterMode,
        ToggleHistogram, ToggleReviewMode,
    },
    state::{FilterPreset, SessionTab, WorkspaceMode},
    theme::colors,
    views::{
        canvas::render_canvas_zone, frame_list::render_list_zone, inspector::render_inspector_zone,
        timeline::render_timeline_zone,
    },
};

pub struct AnalyzerWorkbench {
    pub tabs: Vec<SessionTab>,
    pub active_tab: usize,
    pub mode: WorkspaceMode,
    pub focus_handle: FocusHandle,
}

impl AnalyzerWorkbench {
    pub fn new(initial_sessions: Vec<(String, AnalysisSession)>, cx: &mut Context<Self>) -> Self {
        let tabs = initial_sessions
            .into_iter()
            .map(|(title, session)| SessionTab::new(title, session))
            .collect();
        Self {
            tabs,
            active_tab: 0,
            mode: WorkspaceMode::Workbench,
            focus_handle: cx.focus_handle(),
        }
    }

    #[inline]
    pub fn active_tab(&self) -> &SessionTab {
        &self.tabs[self.active_tab]
    }

    #[inline]
    pub fn active_tab_mut(&mut self) -> &mut SessionTab {
        &mut self.tabs[self.active_tab]
    }

    fn on_next_frame(&mut self, _: &NextFrame, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().step_frame(1, window);
        cx.notify();
    }

    fn on_prev_frame(&mut self, _: &PrevFrame, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().step_frame(-1, window);
        cx.notify();
    }

    fn on_next_keyframe(&mut self, _: &NextKeyframe, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().step_keyframe(true, window);
        cx.notify();
    }

    fn on_prev_keyframe(&mut self, _: &PrevKeyframe, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().step_keyframe(false, window);
        cx.notify();
    }

    fn on_next_problem(&mut self, _: &NextProblem, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().step_problem(true, window);
        cx.notify();
    }

    fn on_prev_problem(&mut self, _: &PrevProblem, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().step_problem(false, window);
        cx.notify();
    }

    fn on_toggle_review(&mut self, _: &ToggleReviewMode, _w: &mut Window, cx: &mut Context<Self>) {
        self.mode = match self.mode {
            WorkspaceMode::Workbench => WorkspaceMode::Review,
            WorkspaceMode::Review => WorkspaceMode::Workbench,
        };
        cx.notify();
    }

    fn on_toggle_filter_mode(
        &mut self,
        _: &ToggleFilterMode,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_tab_mut().toggle_filter_mode();
        cx.notify();
    }

    fn on_chan_rgb(&mut self, _: &SelectChannelRgb, w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().set_channel_view(ChannelView::Rgb, w);
        cx.notify();
    }

    fn on_chan_y(&mut self, _: &SelectChannelY, w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut()
            .set_channel_view(ChannelView::LumaY, w);
        cx.notify();
    }

    fn on_chan_u(&mut self, _: &SelectChannelU, w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut()
            .set_channel_view(ChannelView::ChromaU, w);
        cx.notify();
    }

    fn on_chan_v(&mut self, _: &SelectChannelV, w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut()
            .set_channel_view(ChannelView::ChromaV, w);
        cx.notify();
    }

    fn on_toggle_hist(&mut self, _: &ToggleHistogram, _w: &mut Window, cx: &mut Context<Self>) {
        let tab = self.active_tab_mut();
        tab.show_histogram = !tab.show_histogram;
        cx.notify();
    }

    fn on_clear(&mut self, _: &ClearSelection, _w: &mut Window, cx: &mut Context<Self>) {
        let tab = self.active_tab_mut();
        tab.set_filter_preset(FilterPreset::None);
        tab.quick_filter = Default::default();
        tab.recompute_visible_frames();
        cx.notify();
    }

    fn on_quit(&mut self, _: &Quit, _w: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }
}

impl Focusable for AnalyzerWorkbench {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AnalyzerWorkbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.mode;
        let active_idx = self.active_tab;

        let tabs_bar = render_top_tab_bar(&self.tabs, active_idx, mode, cx);
        let filter_bar = render_filter_bar(self.active_tab(), cx);
        let timeline = render_timeline_zone(self.active_tab(), window, cx);
        let list = if mode == WorkspaceMode::Workbench {
            Some(render_list_zone(self.active_tab(), window, cx))
        } else {
            None
        };
        let canvas = render_canvas_zone(self.active_tab(), window, cx);
        let inspector = if mode == WorkspaceMode::Workbench {
            Some(render_inspector_zone(self.active_tab(), window, cx))
        } else {
            None
        };

        div()
            .key_context("AnalyzerWorkbench")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_next_frame))
            .on_action(cx.listener(Self::on_prev_frame))
            .on_action(cx.listener(Self::on_next_keyframe))
            .on_action(cx.listener(Self::on_prev_keyframe))
            .on_action(cx.listener(Self::on_next_problem))
            .on_action(cx.listener(Self::on_prev_problem))
            .on_action(cx.listener(Self::on_toggle_review))
            .on_action(cx.listener(Self::on_toggle_filter_mode))
            .on_action(cx.listener(Self::on_chan_rgb))
            .on_action(cx.listener(Self::on_chan_y))
            .on_action(cx.listener(Self::on_chan_u))
            .on_action(cx.listener(Self::on_chan_v))
            .on_action(cx.listener(Self::on_toggle_hist))
            .on_action(cx.listener(Self::on_clear))
            .on_action(cx.listener(Self::on_quit))
            .size_full()
            .bg(colors::bg_canvas())
            .text_color(colors::text_primary())
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(tabs_bar)
            .child(filter_bar)
            .child(timeline)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .children(list)
                    .child(canvas)
                    .children(inspector),
            )
    }
}

fn render_top_tab_bar(
    tabs: &[SessionTab],
    active_idx: usize,
    mode: WorkspaceMode,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement + use<> {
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
                .children(tabs.iter().enumerate().map(|(idx, tab)| {
                    let is_active = idx == active_idx;
                    let fmt_badge = match tab.session.format {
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
                    };
                    let err_count = tab.session.summary.error_count;
                    div()
                        .id(("session-tab", idx))
                        .px_2()
                        .py(px(4.))
                        .rounded_sm()
                        .text_xs()
                        .cursor_pointer()
                        .bg(if is_active {
                            colors::bg_surface()
                        } else {
                            colors::bg_panel()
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
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            this.active_tab = idx;
                            this.active_tab_mut().refresh_gpu_image(Some(window));
                            cx.notify();
                        }))
                        .child(div().text_color(colors::config_cyan()).child(fmt_badge))
                        .child(
                            div()
                                .text_color(colors::text_primary())
                                .child(tab.title.clone()),
                        )
                        .when(err_count > 0, |el| {
                            el.child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(colors::error_crimson())
                                    .text_color(colors::text_primary())
                                    .child(format!("{err_count} err")),
                            )
                        })
                })),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(colors::text_muted())
                        .child("←/→ Step · Shift+←/→ IDR · [/] Issues · 1-4 YUV · Tab Mode"),
                )
                .child(
                    div()
                        .id("mode-toggle")
                        .px_2()
                        .py(px(3.))
                        .rounded_sm()
                        .text_xs()
                        .cursor_pointer()
                        .bg(colors::bg_elevated())
                        .border_1()
                        .border_color(colors::border_bright())
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.mode = match this.mode {
                                WorkspaceMode::Workbench => WorkspaceMode::Review,
                                WorkspaceMode::Review => WorkspaceMode::Workbench,
                            };
                            cx.notify();
                        }))
                        .child(match mode {
                            WorkspaceMode::Workbench => "Mode: Workbench",
                            WorkspaceMode::Review => "Mode: Review (Tab)",
                        }),
                ),
        )
}

fn render_filter_bar(
    tab: &SessionTab,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement + use<> {
    let presets = [
        ("All", FilterPreset::None),
        ("Keyframes", FilterPreset::Keyframes),
        ("Errors", FilterPreset::Errors),
        ("Video", FilterPreset::VideoOnly),
        ("CTS != 0", FilterPreset::NonZeroCts),
    ];

    div()
        .h(px(34.))
        .w_full()
        .px_3()
        .bg(colors::bg_surface())
        .border_b_1()
        .border_color(colors::border())
        .flex()
        .items_center()
        .justify_between()
        .text_xs()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_color(colors::text_muted())
                        .child("Filter / Expr:"),
                )
                .child(
                    div()
                        .px_2()
                        .py(px(2.))
                        .rounded_sm()
                        .bg(colors::bg_canvas())
                        .border_1()
                        .border_color(colors::border())
                        .text_color(colors::text_primary())
                        .child(tab.filter_preset.label()),
                )
                .children(
                    presets
                        .into_iter()
                        .enumerate()
                        .map(|(idx, (name, preset))| {
                            let active = tab.filter_preset == preset;
                            div()
                                .id(("preset-chip", idx))
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(if active {
                                    colors::accent_blue_dim()
                                } else {
                                    colors::bg_elevated()
                                })
                                .border_1()
                                .border_color(if active {
                                    colors::accent_blue()
                                } else {
                                    colors::border()
                                })
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    this.active_tab_mut().set_filter_preset(preset);
                                    cx.notify();
                                }))
                                .child(name)
                        }),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .id("filter-mode-btn")
                        .px_2()
                        .py(px(2.))
                        .rounded_sm()
                        .bg(colors::bg_elevated())
                        .border_1()
                        .border_color(colors::border_bright())
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.active_tab_mut().toggle_filter_mode();
                            cx.notify();
                        }))
                        .child(match tab.filter_mode {
                            FilterMode::Filter => "Action: Filter (Hide)",
                            FilterMode::Highlight => "Action: Highlight (Dim)",
                        }),
                )
                .child(
                    div()
                        .text_color(colors::text_muted())
                        .child(format!("Showing {} rows", tab.visible_frame_ids.len())),
                ),
        )
}
