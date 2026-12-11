use std::path::PathBuf;

use analyzer_core::{
    AnalysisSession, FilterMode, InputFormat, export_doctor_json, export_doctor_markdown,
    export_sample_bytes,
};
use analyzer_decode::ChannelView;
use gpui::{
    Context, ExternalPaths, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseMoveEvent, MouseUpEvent, ParentElement, PathPromptOptions, Render,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    actions::{
        ClearMarks, ClearSelection, ExportReport, ExportSlice, FocusFilter, MarkIn, MarkOut,
        NextFrame, NextKeyframe, NextProblem, OpenFile, PrevFrame, PrevKeyframe, PrevProblem, Quit,
        ResetZoom, SelectChannelRgb, SelectChannelU, SelectChannelV, SelectChannelY,
        ToggleFilterMode, ToggleHistogram, ToggleReviewMode, ZoomIn, ZoomOut,
    },
    state::{FilterPreset, SessionTab, WorkspaceMode},
    theme::colors,
    views::{
        canvas::render_canvas_zone, frame_list::render_list_zone, inspector::render_inspector_zone,
        timeline::render_timeline_zone,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveDivider {
    LeftList,
    RightInspector,
}

pub struct AnalyzerWorkbench {
    pub tabs: Vec<SessionTab>,
    pub active_tab: usize,
    pub mode: WorkspaceMode,
    pub focus_handle: FocusHandle,

    pub list_width: f32,
    pub inspector_width: f32,
    pub resizing_divider: Option<(ActiveDivider, f32, f32)>,

    pub filter_editing: bool,
    pub status_message: Option<(String, bool)>,
}

impl AnalyzerWorkbench {
    pub fn new(
        initial_sessions: Vec<(String, Option<PathBuf>, AnalysisSession)>,
        cx: &mut Context<Self>,
    ) -> Self {
        let tabs = initial_sessions
            .into_iter()
            .map(|(title, path, session)| SessionTab::new(title, path, session))
            .collect();
        Self {
            tabs,
            active_tab: 0,
            mode: WorkspaceMode::Workbench,
            focus_handle: cx.focus_handle(),
            list_width: 360.0,
            inspector_width: 500.0,
            resizing_divider: None,
            filter_editing: false,
            status_message: None,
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

    pub fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error));
    }

    pub fn open_paths(&mut self, paths: Vec<PathBuf>, window: Option<&mut Window>) {
        let mut last_opened = None;
        let mut errors = Vec::new();

        for path in paths {
            match AnalysisSession::open_file(&path) {
                Ok(session) => {
                    let title = session.name.clone();
                    let tab = SessionTab::new(title, Some(path), session);
                    self.tabs.push(tab);
                    last_opened = Some(self.tabs.len() - 1);
                }
                Err(err) => {
                    errors.push(format!("{}: {err}", path.display()));
                }
            }
        }

        if let Some(idx) = last_opened {
            self.active_tab = idx;
            self.active_tab_mut().refresh_gpu_image(window);
            let name = self.active_tab().title.clone();
            self.set_status(format!("Opened {name}"), false);
        }
        if !errors.is_empty() {
            self.set_status(errors.join("; "), true);
        }
    }

    pub fn close_tab(&mut self, idx: usize, window: &mut Window) {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() {
            return;
        }
        let mut removed = self.tabs.remove(idx);
        if let Some(img) = removed.cached_render_image.take() {
            let _ = window.drop_image(img);
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.active_tab_mut().refresh_gpu_image(Some(window));
    }

    pub fn prompt_open_file(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Open Media Stream or Capture".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |workbench, cx| {
                workbench.open_paths(paths, None);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn prompt_export_slice(&mut self, cx: &mut Context<Self>) {
        let tab = self.active_tab();
        let Some(range) = tab.effective_export_range() else {
            self.set_status("No frame range available to export", true);
            cx.notify();
            return;
        };
        let format = tab.session.format;
        let ext = match format {
            InputFormat::Flv => "flv",
            InputFormat::AnnexBH264 => "h264",
            InputFormat::AnnexBHevc => "h265",
            InputFormat::Av1Obu => "obu",
            InputFormat::Ivf => "ivf",
            InputFormat::AacAdts => "aac",
            other => {
                self.set_status(
                    format!("Sample export not supported for {}", other.short_label()),
                    true,
                );
                cx.notify();
                return;
            }
        };
        let default_dir = tab
            .source_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = format!("slice_{}_{}.{}", range.start_frame, range.end_frame, ext);
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |workbench, cx| {
                let res = export_sample_bytes(&workbench.active_tab().session, range)
                    .and_then(|bytes| std::fs::write(&dest, &bytes).map_err(Into::into));
                match res {
                    Ok(()) => {
                        workbench
                            .set_status(format!("Exported GOP slice to {}", dest.display()), false);
                    }
                    Err(err) => {
                        workbench.set_status(format!("Export failed: {err}"), true);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn prompt_export_report(&mut self, cx: &mut Context<Self>) {
        let tab = self.active_tab();
        let default_dir = tab
            .source_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = format!("{}_doctor.md", tab.title.replace(' ', "_"));
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |workbench, cx| {
                let session = &workbench.active_tab().session;
                let content_res = if dest
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                {
                    export_doctor_json(session)
                } else {
                    Ok(export_doctor_markdown(session))
                };
                match content_res.and_then(|txt| std::fs::write(&dest, txt).map_err(Into::into)) {
                    Ok(()) => {
                        workbench.set_status(
                            format!("Saved Stream Doctor report to {}", dest.display()),
                            false,
                        );
                    }
                    Err(err) => {
                        workbench.set_status(format!("Report save failed: {err}"), true);
                    }
                }
                cx.notify();
            });
        })
        .detach();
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

    fn on_focus_filter(&mut self, _: &FocusFilter, _w: &mut Window, cx: &mut Context<Self>) {
        self.filter_editing = true;
        cx.notify();
    }

    fn on_open_file(&mut self, _: &OpenFile, _w: &mut Window, cx: &mut Context<Self>) {
        self.prompt_open_file(cx);
    }

    fn on_export_slice(&mut self, _: &ExportSlice, _w: &mut Window, cx: &mut Context<Self>) {
        self.prompt_export_slice(cx);
    }

    fn on_export_report(&mut self, _: &ExportReport, _w: &mut Window, cx: &mut Context<Self>) {
        self.prompt_export_report(cx);
    }

    fn on_mark_in(&mut self, _: &MarkIn, _w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().set_mark_in();
        cx.notify();
    }

    fn on_mark_out(&mut self, _: &MarkOut, _w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().set_mark_out();
        cx.notify();
    }

    fn on_clear_marks(&mut self, _: &ClearMarks, _w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().clear_marks();
        cx.notify();
    }

    fn on_zoom_in(&mut self, _: &ZoomIn, _w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().adjust_zoom(1.25);
        cx.notify();
    }

    fn on_zoom_out(&mut self, _: &ZoomOut, _w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().adjust_zoom(1.0 / 1.25);
        cx.notify();
    }

    fn on_reset_zoom(&mut self, _: &ResetZoom, _w: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_mut().set_zoom(1.0);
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
        if self.filter_editing {
            self.filter_editing = false;
        } else {
            let tab = self.active_tab_mut();
            tab.set_filter_preset(FilterPreset::None);
            tab.quick_filter = Default::default();
            tab.recompute_visible_frames();
        }
        cx.notify();
    }

    fn on_quit(&mut self, _: &Quit, _w: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        if !self.filter_editing {
            return;
        }
        let ks = &ev.keystroke;
        if ks.key == "enter" || ks.key == "escape" {
            self.active_tab_mut().apply_filter_input();
            self.filter_editing = false;
            cx.notify();
            return;
        }
        if ks.key == "backspace" {
            let tab = self.active_tab_mut();
            tab.filter_input.pop();
            tab.filter_preset = FilterPreset::None;
            tab.apply_filter_input();
            cx.notify();
            return;
        }
        if (ks.modifiers.platform || ks.modifiers.control) && ks.key == "v" {
            if let Some(item) = cx.read_from_clipboard()
                && let Some(text) = item.text()
            {
                let tab = self.active_tab_mut();
                tab.filter_input.push_str(&text);
                tab.filter_preset = FilterPreset::None;
                tab.apply_filter_input();
                cx.notify();
            }
            return;
        }
        if !ks.modifiers.platform
            && !ks.modifiers.control
            && let Some(ch) = &ks.key_char
            && !ch.chars().any(char::is_control)
        {
            let tab = self.active_tab_mut();
            tab.filter_input.push_str(ch);
            tab.filter_preset = FilterPreset::None;
            tab.apply_filter_input();
            cx.notify();
        }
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
        let filter_editing = self.filter_editing;
        let key_ctx = if filter_editing {
            "AnalyzerWorkbench editing=true"
        } else {
            "AnalyzerWorkbench editing=false"
        };

        let tabs_bar = render_top_tab_bar(&self.tabs, active_idx, mode, cx);
        let filter_bar = render_filter_bar(self.active_tab(), filter_editing, cx);
        let timeline = render_timeline_zone(self.active_tab(), window, cx);
        let list = if mode == WorkspaceMode::Workbench {
            Some(render_list_zone(
                self.active_tab(),
                self.list_width,
                window,
                cx,
            ))
        } else {
            None
        };
        let canvas = render_canvas_zone(self.active_tab(), window, cx);
        let inspector = if mode == WorkspaceMode::Workbench {
            Some(render_inspector_zone(
                self.active_tab(),
                self.inspector_width,
                window,
                cx,
            ))
        } else {
            None
        };
        let status_bar = render_status_bar(self.active_tab(), &self.status_message);

        div()
            .key_context(key_ctx)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if !paths.0.is_empty() {
                    this.open_paths(paths.0.to_vec(), Some(window));
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _w, cx| {
                if let Some((divider, start_x, start_w)) = this.resizing_divider {
                    let cur_x: f32 = ev.position.x.into();
                    let dx = cur_x - start_x;
                    match divider {
                        ActiveDivider::LeftList => {
                            this.list_width = (start_w + dx).clamp(220.0, 640.0);
                        }
                        ActiveDivider::RightInspector => {
                            this.inspector_width = (start_w - dx).clamp(320.0, 860.0);
                        }
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                    if this.resizing_divider.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_action(cx.listener(Self::on_next_frame))
            .on_action(cx.listener(Self::on_prev_frame))
            .on_action(cx.listener(Self::on_next_keyframe))
            .on_action(cx.listener(Self::on_prev_keyframe))
            .on_action(cx.listener(Self::on_next_problem))
            .on_action(cx.listener(Self::on_prev_problem))
            .on_action(cx.listener(Self::on_toggle_review))
            .on_action(cx.listener(Self::on_toggle_filter_mode))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_open_file))
            .on_action(cx.listener(Self::on_export_slice))
            .on_action(cx.listener(Self::on_export_report))
            .on_action(cx.listener(Self::on_mark_in))
            .on_action(cx.listener(Self::on_mark_out))
            .on_action(cx.listener(Self::on_clear_marks))
            .on_action(cx.listener(Self::on_zoom_in))
            .on_action(cx.listener(Self::on_zoom_out))
            .on_action(cx.listener(Self::on_reset_zoom))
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
                    .when_some(list, |el, list_el| {
                        el.child(list_el).child(render_divider(
                            "div-left",
                            ActiveDivider::LeftList,
                            self.list_width,
                            cx,
                        ))
                    })
                    .child(canvas)
                    .when_some(inspector, |el, insp_el| {
                        el.child(render_divider(
                            "div-right",
                            ActiveDivider::RightInspector,
                            self.inspector_width,
                            cx,
                        ))
                        .child(insp_el)
                    }),
            )
            .child(status_bar)
    }
}

fn render_divider(
    id: &'static str,
    divider: ActiveDivider,
    current_width: f32,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    div()
        .id(id)
        .w(px(5.))
        .h_full()
        .bg(colors::bg_panel())
        .border_x_1()
        .border_color(colors::border())
        .cursor_col_resize()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &gpui::MouseDownEvent, _w, cx| {
                let start_x: f32 = ev.position.x.into();
                this.resizing_divider = Some((divider, start_x, current_width));
                cx.notify();
            }),
        )
}

fn render_top_tab_bar(
    tabs: &[SessionTab],
    active_idx: usize,
    mode: WorkspaceMode,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement + use<> {
    let can_close = tabs.len() > 1;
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
                        .when(can_close, |el| {
                            el.child(
                                div()
                                    .id(("close-tab", idx))
                                    .px_1()
                                    .text_color(colors::text_muted())
                                    .on_click(cx.listener(move |this, _ev, window, cx| {
                                        this.close_tab(idx, window);
                                        cx.notify();
                                    }))
                                    .child("×"),
                            )
                        })
                }))
                .child(
                    div()
                        .id("open-file-btn")
                        .px_2()
                        .py(px(4.))
                        .rounded_sm()
                        .text_xs()
                        .bg(colors::bg_elevated())
                        .border_1()
                        .border_color(colors::border_bright())
                        .text_color(colors::text_primary())
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.prompt_open_file(cx);
                        }))
                        .child("+ Open (Cmd+O)"),
                ),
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
                        .child("←/→ Step · I/O Marks · / Filter · Scroll Zoom · Tab Mode"),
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
    filter_editing: bool,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement + use<> {
    let presets = [
        ("All", FilterPreset::None),
        ("Keyframes", FilterPreset::Keyframes),
        ("Errors", FilterPreset::Errors),
        ("Video", FilterPreset::VideoOnly),
        ("CTS != 0", FilterPreset::NonZeroCts),
    ];

    let expr_display = if tab.filter_input.is_empty() && !filter_editing {
        "Click or press / to filter (e.g. frame.type == \"key\" && !frame.corrupted)".to_owned()
    } else if filter_editing {
        format!("{}|", tab.filter_input)
    } else {
        tab.filter_input.clone()
    };

    div()
        .h(px(36.))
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
                        .id("filter-expr-input")
                        .min_w(px(340.))
                        .px_2()
                        .py(px(3.))
                        .rounded_sm()
                        .bg(colors::bg_canvas())
                        .border_1()
                        .border_color(if tab.filter_error.is_some() {
                            colors::error_crimson()
                        } else if filter_editing {
                            colors::accent_blue()
                        } else {
                            colors::border()
                        })
                        .text_color(if tab.filter_input.is_empty() && !filter_editing {
                            colors::text_muted()
                        } else {
                            colors::text_primary()
                        })
                        .cursor_text()
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.filter_editing = true;
                            cx.notify();
                        }))
                        .child(expr_display),
                )
                .when_some(tab.filter_error.clone(), |el, err| {
                    el.child(div().text_color(colors::error_crimson()).child(err))
                })
                .children(
                    presets
                        .into_iter()
                        .enumerate()
                        .map(|(idx, (name, preset))| {
                            let active =
                                tab.filter_preset == preset && !tab.filter_input.is_empty();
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
                                    this.filter_editing = false;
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
                        .child(format!("Rows: {}", tab.visible_frame_ids.len())),
                ),
        )
}

fn render_status_bar(
    tab: &SessionTab,
    status_message: &Option<(String, bool)>,
) -> impl IntoElement {
    let range_txt = match tab.normalized_mark_range() {
        Some((s, e)) => format!("Range [I:#{s}..O:#{e}]"),
        None => "Range: current frame".to_owned(),
    };
    div()
        .h(px(24.))
        .w_full()
        .px_3()
        .bg(colors::bg_panel())
        .border_t_1()
        .border_color(colors::border())
        .flex()
        .items_center()
        .justify_between()
        .text_xs()
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .text_color(colors::text_muted())
                .child(format!("Format: {}", tab.session.format.short_label()))
                .child(range_txt)
                .child(format!("Zoom: {:.0}%", tab.canvas_zoom * 100.0)),
        )
        .child(match status_message {
            Some((msg, is_err)) => div()
                .text_color(if *is_err {
                    colors::error_crimson()
                } else {
                    colors::audio_emerald()
                })
                .child(msg.clone()),
            None => div()
                .text_color(colors::text_muted())
                .child("Drop FLV / H.264 / HEVC / IVF / OBU / AAC / PCAP / RTSP / SDP files anywhere to inspect"),
        })
}
