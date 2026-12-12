use std::{cell::Cell, path::PathBuf, sync::Arc};

use analyzer_app::PreparedSession;
use analyzer_app::{AppCommand, FilterPreset, InspectorTab, WorkspaceMode};
use analyzer_decode::ChannelView;
use gpui::{
    AppContext as _, Context, Entity, ExternalPaths, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Render, Styled, Subscription, Window, assets::IconName, div, px,
};
use gpui_kit::component::{
    WindowExt as _,
    command::{Command, CommandGroup, CommandItem, CommandState},
    dock::{BasePanelView, DockArea, DockLayout, DockPlacement, DockSkin, PanelHandle},
};

use crate::{
    actions::{
        ClearMarks, ClearSelection, ExportReport, ExportSlice, FocusFilter, MarkIn, MarkOut,
        NextFrame, NextInspectorRow, NextKeyframe, NextProblem, OpenCommandPalette, OpenFile,
        PrevFrame, PrevInspectorRow, PrevKeyframe, PrevProblem, Quit, ResetZoom, SelectChannelRgb,
        SelectChannelU, SelectChannelV, SelectChannelY, ToggleFilterMode, ToggleHistogram,
        ToggleLiveBar, ToggleReviewMode, ZoomIn, ZoomOut,
    },
    panels::{
        FilterBar, InspectorPanel, ListPanel, LiveBar, StagePanel, StatusBar, TimelinePanel,
        TopBar, TopBarEvent,
    },
    stores::{AppServices, AudioContextStore, EngineStore, ViewportStore},
    theme::colors,
};

pub struct AnalyzerWorkbench {
    services: AppServices,
    focus_handle: FocusHandle,
    top_bar: Entity<TopBar>,
    live_bar: Entity<LiveBar>,
    filter_bar: Entity<FilterBar>,
    timeline: Entity<TimelinePanel>,
    dock_area: Entity<DockArea>,
    status_bar: Entity<StatusBar>,
    _subscriptions: Vec<Subscription>,
}

impl AnalyzerWorkbench {
    pub fn new(
        initial_sessions: Vec<(String, Option<PathBuf>, PreparedSession)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let viewport = cx.new(|_| ViewportStore::default());
        let engine = cx.new(|_| EngineStore::new(initial_sessions));
        engine.update(cx, |store, cx| store.start_background_tasks(cx));
        let audio_context = cx.new(|cx| AudioContextStore::new(engine.clone(), cx));
        let services = AppServices {
            engine,
            viewport,
            audio_context,
        };

        let top_bar = cx.new(|cx| TopBar::new(services.clone(), cx));
        let live_bar = cx.new(|cx| LiveBar::new(services.clone(), window, cx));
        let filter_bar = cx.new(|cx| FilterBar::new(services.clone(), window, cx));
        let timeline = cx.new(|cx| TimelinePanel::new(services.clone(), cx));
        let list_panel = cx.new(|cx| ListPanel::new(services.clone(), cx));
        let stage_panel = cx.new(|cx| StagePanel::new(services.clone(), cx));
        let inspector_panel = cx.new(|cx| InspectorPanel::new(services.clone(), cx));
        let status_bar = cx.new(|cx| StatusBar::new(services.clone(), cx));

        let list_view: Arc<dyn BasePanelView> = Arc::new(PanelHandle::new(list_panel));
        let stage_view: Arc<dyn BasePanelView> = Arc::new(PanelHandle::new(stage_panel));
        let inspector_view: Arc<dyn BasePanelView> = Arc::new(PanelHandle::new(inspector_panel));

        let (dock_area, _dock_skin) = DockSkin::dock_area("yams-dock", Some(1), window, cx);
        dock_area.update(cx, |area, cx| {
            area.set_center(
                DockLayout::h_split()
                    .child(DockLayout::tabs().panel_view(list_view, cx), Some(px(540.)))
                    .child(DockLayout::tabs().panel_view(stage_view, cx), None),
                window,
                cx,
            );
            area.set_dock(
                DockPlacement::Bottom,
                DockLayout::tabs().panel_view(inspector_view, cx),
                window,
                cx,
            );
            area.set_dock_size(DockPlacement::Bottom, px(300.), window, cx);
            area.set_dock_collapsible(DockPlacement::Bottom, true, window, cx);
        });

        let sub_engine = cx.observe_in(&services.engine, window, |this, store, window, cx| {
            // A successful connection closes the URL input asynchronously.
            if !store.read(cx).engine.live_bar_open && this.live_bar.read(cx).is_focused(window, cx)
            {
                window.focus(&this.focus_handle, cx);
            }
            cx.notify();
        });
        let sub_top_bar = cx.subscribe_in(&top_bar, window, Self::on_top_bar_event);

        Self {
            services,
            focus_handle: cx.focus_handle(),
            top_bar,
            live_bar,
            filter_bar,
            timeline,
            dock_area,
            status_bar,
            _subscriptions: vec![sub_engine, sub_top_bar],
        }
    }

    fn toggle_live_bar_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::ToggleLiveBar, Some(window), cx);
        let open = self.services.engine.read(cx).engine.live_bar_open;
        if open {
            self.live_bar
                .update(cx, |bar, cx| bar.focus_input(window, cx));
        } else {
            window.focus(&self.focus_handle, cx);
        }
    }

    fn toggle_workspace_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::ToggleReviewMode, Some(window), cx);
        let mode = self.services.engine.read(cx).engine.mode;
        self.dock_area.update(cx, |area, cx| {
            let bottom_open = area.is_dock_open(DockPlacement::Bottom);
            match mode {
                WorkspaceMode::Review if bottom_open => {
                    area.toggle_dock(DockPlacement::Bottom, window, cx);
                }
                WorkspaceMode::Workbench if !bottom_open => {
                    area.toggle_dock(DockPlacement::Bottom, window, cx);
                }
                _ => {}
            }
        });
    }

    fn on_top_bar_event(
        &mut self,
        _emitter: &Entity<TopBar>,
        event: &TopBarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TopBarEvent::ToggleLiveBar => self.toggle_live_bar_and_focus(window, cx),
            TopBarEvent::ToggleMode => self.toggle_workspace_mode(window, cx),
            TopBarEvent::OpenCommandPalette => self.open_command_palette(window, cx),
            TopBarEvent::ShowProblems(id) => {
                // The badge also works on a background tab and in Review mode.
                if self.services.engine.read(cx).active_tab().id != *id {
                    self.services
                        .dispatch(AppCommand::SwitchTab(*id), Some(window), cx);
                }
                if self.services.engine.read(cx).engine.mode == WorkspaceMode::Review {
                    self.toggle_workspace_mode(window, cx);
                }
                self.services.dispatch(
                    AppCommand::SetInspectorTab(analyzer_app::InspectorTab::Problems),
                    Some(window),
                    cx,
                );
                window.focus(&self.focus_handle, cx);
            }
        }
    }

    fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
            return;
        }

        let cmd_state = cx.new(|cx| CommandState::new(window, cx));
        let initial_focus = Cell::new(true);
        let svc = self.services.clone();
        let filter_bar = self.filter_bar.clone();
        let workbench = cx.entity().downgrade();

        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                cmd_state.focus_handle(cx).focus(window, cx);
            }

            let svc_confirm = svc.clone();
            let filter_bar_confirm = filter_bar.clone();
            let workbench_confirm = workbench.clone();

            let command = Command::new(&cmd_state)
                .bordered(false)
                .highlight_matches(true)
                .placeholder("Type a command or search...")
                .group(
                    CommandGroup::new()
                        .label("Stream & Export")
                        .item(
                            CommandItem::new()
                                .label("Open Media File…")
                                .icon(IconName::FolderOpen)
                                .keywords(["open", "file", "flv", "pcap", "h264"])
                                .action(Box::new(OpenFile)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Toggle Live Stream Pull")
                                .icon(IconName::Radio)
                                .keywords(["live", "rtmp", "rtsp", "http", "stream"])
                                .action(Box::new(ToggleLiveBar)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Export Video or Audio Clip…")
                                .icon(IconName::Scissors)
                                .keywords(["export", "clip", "range", "slice", "trim"])
                                .action(Box::new(ExportSlice)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Export Doctor Report (Markdown / JSON)…")
                                .icon(IconName::FileText)
                                .keywords(["doctor", "report", "markdown", "json", "export"])
                                .action(Box::new(ExportReport)),
                        ),
                )
                .group(
                    CommandGroup::new()
                        .label("Navigation & Filter")
                        .item(
                            CommandItem::new()
                                .label("Focus Filter Input")
                                .icon(IconName::Search)
                                .keywords(["filter", "search", "query"])
                                .action(Box::new(FocusFilter)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Next Keyframe")
                                .icon(IconName::ChevronRight)
                                .keywords(["next", "keyframe", "idr"])
                                .action(Box::new(NextKeyframe)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Previous Keyframe")
                                .icon(IconName::ChevronLeft)
                                .keywords(["prev", "previous", "keyframe", "idr"])
                                .action(Box::new(PrevKeyframe)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Next Diagnostic Problem")
                                .icon(IconName::Activity)
                                .keywords(["problem", "issue", "error", "warning"])
                                .action(Box::new(NextProblem)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Toggle Filter / Highlight Mode")
                                .icon(IconName::Funnel)
                                .keywords(["filter", "highlight", "dim", "hide"])
                                .action(Box::new(ToggleFilterMode)),
                        ),
                )
                .group(
                    CommandGroup::new()
                        .label("Timeline & View")
                        .item(
                            CommandItem::new()
                                .label("Switch Workbench / Review Mode")
                                .icon(IconName::PanelBottom)
                                .keywords(["mode", "workbench", "review", "dock"])
                                .action(Box::new(ToggleReviewMode)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Set Export Start at Selected Frame")
                                .icon(IconName::Bookmark)
                                .keywords(["mark", "in", "start", "range", "trim"])
                                .action(Box::new(MarkIn)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Set Export End at Selected Frame")
                                .icon(IconName::Bookmark)
                                .keywords(["mark", "out", "end", "range", "trim"])
                                .action(Box::new(MarkOut)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Clear Export Range")
                                .icon(IconName::X)
                                .keywords(["clear", "mark", "range"])
                                .action(Box::new(ClearMarks)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Toggle Video Histogram")
                                .icon(IconName::ChartColumn)
                                .keywords(["histogram", "luma", "video"])
                                .action(Box::new(ToggleHistogram)),
                        )
                        .item(
                            CommandItem::new()
                                .label("Reset Canvas Zoom")
                                .icon(IconName::RefreshCw)
                                .keywords(["zoom", "reset", "100%"])
                                .action(Box::new(ResetZoom)),
                        ),
                )
                .on_confirm(move |ix, window, cx| {
                    window.close_dialog(cx);
                    match (ix.section, ix.row) {
                        (0, 0) => svc_confirm.dispatch(
                            AppCommand::RequestOpenFileDialog,
                            Some(window),
                            cx,
                        ),
                        (0, 1) => {
                            let _ = workbench_confirm.update(cx, |wb, cx| {
                                wb.toggle_live_bar_and_focus(window, cx);
                            });
                        }
                        (0, 2) => {
                            svc_confirm.dispatch(AppCommand::RequestExportSlice, Some(window), cx)
                        }
                        (0, 3) => {
                            svc_confirm.dispatch(AppCommand::RequestExportReport, Some(window), cx)
                        }
                        (1, 0) => {
                            filter_bar_confirm.update(cx, |bar, cx| {
                                bar.focus_input(window, cx);
                            });
                        }
                        (1, 1) => svc_confirm.dispatch(
                            AppCommand::StepKeyframe { forward: true },
                            Some(window),
                            cx,
                        ),
                        (1, 2) => svc_confirm.dispatch(
                            AppCommand::StepKeyframe { forward: false },
                            Some(window),
                            cx,
                        ),
                        (1, 3) => svc_confirm.dispatch(
                            AppCommand::StepProblem { forward: true },
                            Some(window),
                            cx,
                        ),
                        (1, 4) => {
                            svc_confirm.dispatch(AppCommand::ToggleFilterMode, Some(window), cx)
                        }
                        (2, 0) => {
                            let _ = workbench_confirm.update(cx, |wb, cx| {
                                wb.toggle_workspace_mode(window, cx);
                            });
                        }
                        (2, 1) => svc_confirm.dispatch(AppCommand::MarkIn, Some(window), cx),
                        (2, 2) => svc_confirm.dispatch(AppCommand::MarkOut, Some(window), cx),
                        (2, 3) => svc_confirm.dispatch(AppCommand::ClearMarks, Some(window), cx),
                        (2, 4) => {
                            svc_confirm.viewport.update(cx, |state, cx| {
                                state.show_histogram = !state.show_histogram;
                                cx.notify();
                            });
                        }
                        (2, 5) => {
                            svc_confirm.viewport.update(cx, |state, cx| {
                                state.video.fit();
                                cx.notify();
                            });
                        }
                        _ => {}
                    }
                });

            dialog
                .w(px(520.))
                .p_0()
                .close_button(false)
                .overlay_closable(true)
                .keyboard(true)
                .child(command)
        });
    }

    fn on_open_command_palette(
        &mut self,
        _: &OpenCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_command_palette(window, cx);
    }

    fn on_next_frame(&mut self, _: &NextFrame, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::StepFrame(1), Some(w), cx);
    }

    fn on_prev_frame(&mut self, _: &PrevFrame, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::StepFrame(-1), Some(w), cx);
    }

    fn on_next_keyframe(&mut self, _: &NextKeyframe, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::StepKeyframe { forward: true }, Some(w), cx);
    }

    fn on_prev_keyframe(&mut self, _: &PrevKeyframe, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::StepKeyframe { forward: false }, Some(w), cx);
    }

    fn on_next_problem(&mut self, _: &NextProblem, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::StepProblem { forward: true }, Some(w), cx);
    }

    fn on_prev_problem(&mut self, _: &PrevProblem, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::StepProblem { forward: false }, Some(w), cx);
    }

    fn step_inspector(&self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.services.engine.read(cx);
        if store.engine.mode != WorkspaceMode::Workbench {
            cx.propagate();
            return;
        }
        let command = match store.active_tab().inspector_tab {
            InspectorTab::SyntaxHex => AppCommand::StepSyntaxNode { forward },
            InspectorTab::Problems => AppCommand::StepProblem { forward },
        };
        self.services.dispatch(command, Some(window), cx);
    }

    fn on_toggle_review(&mut self, _: &ToggleReviewMode, w: &mut Window, cx: &mut Context<Self>) {
        self.toggle_workspace_mode(w, cx);
    }

    fn on_toggle_filter_mode(
        &mut self,
        _: &ToggleFilterMode,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.services
            .dispatch(AppCommand::ToggleFilterMode, Some(w), cx);
    }

    fn on_focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_bar
            .update(cx, |bar, cx| bar.focus_input(window, cx));
    }

    fn on_toggle_live_bar(
        &mut self,
        _: &ToggleLiveBar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_live_bar_and_focus(window, cx);
    }

    fn on_open_file(&mut self, _: &OpenFile, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::RequestOpenFileDialog, Some(w), cx);
    }

    fn on_export_slice(&mut self, _: &ExportSlice, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::RequestExportSlice, Some(w), cx);
    }

    fn on_export_report(&mut self, _: &ExportReport, w: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::RequestExportReport, Some(w), cx);
    }

    fn on_mark_in(&mut self, _: &MarkIn, w: &mut Window, cx: &mut Context<Self>) {
        self.services.dispatch(AppCommand::MarkIn, Some(w), cx);
    }

    fn on_mark_out(&mut self, _: &MarkOut, w: &mut Window, cx: &mut Context<Self>) {
        self.services.dispatch(AppCommand::MarkOut, Some(w), cx);
    }

    fn on_clear_marks(&mut self, _: &ClearMarks, w: &mut Window, cx: &mut Context<Self>) {
        self.services.dispatch(AppCommand::ClearMarks, Some(w), cx);
    }

    fn on_zoom_in(&mut self, _: &ZoomIn, _w: &mut Window, cx: &mut Context<Self>) {
        self.services.viewport.update(cx, |state, cx| {
            state.adjust_zoom(1.25);
            cx.notify();
        });
    }

    fn on_zoom_out(&mut self, _: &ZoomOut, _w: &mut Window, cx: &mut Context<Self>) {
        self.services.viewport.update(cx, |state, cx| {
            state.adjust_zoom(1.0 / 1.25);
            cx.notify();
        });
    }

    fn on_reset_zoom(&mut self, _: &ResetZoom, _w: &mut Window, cx: &mut Context<Self>) {
        self.services.viewport.update(cx, |state, cx| {
            state.video.fit();
            cx.notify();
        });
    }

    fn set_channel(&mut self, ch: ChannelView, w: &mut Window, cx: &mut Context<Self>) {
        self.services.engine.update(cx, |store, cx| {
            store.refresh_channel_view(ch, Some(w), cx);
        });
    }

    fn on_chan_rgb(&mut self, _: &SelectChannelRgb, w: &mut Window, cx: &mut Context<Self>) {
        self.set_channel(ChannelView::Rgb, w, cx);
    }

    fn on_chan_y(&mut self, _: &SelectChannelY, w: &mut Window, cx: &mut Context<Self>) {
        self.set_channel(ChannelView::LumaY, w, cx);
    }

    fn on_chan_u(&mut self, _: &SelectChannelU, w: &mut Window, cx: &mut Context<Self>) {
        self.set_channel(ChannelView::ChromaU, w, cx);
    }

    fn on_chan_v(&mut self, _: &SelectChannelV, w: &mut Window, cx: &mut Context<Self>) {
        self.set_channel(ChannelView::ChromaV, w, cx);
    }

    fn on_toggle_hist(&mut self, _: &ToggleHistogram, _w: &mut Window, cx: &mut Context<Self>) {
        self.services.viewport.update(cx, |state, cx| {
            state.show_histogram = !state.show_histogram;
            cx.notify();
        });
    }

    fn on_clear(&mut self, _: &ClearSelection, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter_bar.read(cx).is_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
            return;
        }
        let store = self.services.engine.read(cx);
        let command = if !store.engine.live_bar_open
            && store.engine.overlay == analyzer_app::OverlayState::None
            && !store.active_tab().filter.filter_input.is_empty()
        {
            AppCommand::ApplyFilterPreset(FilterPreset::None)
        } else {
            AppCommand::ClearSelection
        };
        self.services.dispatch(command, Some(window), cx);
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
        let editing_input = self.filter_bar.read(cx).is_focused(window, cx)
            || self.live_bar.read(cx).is_focused(window, cx);
        let key_ctx = if editing_input {
            "AnalyzerWorkbench editing=true"
        } else {
            "AnalyzerWorkbench editing=false"
        };

        let svc_drop = self.services.clone();

        div()
            .key_context(key_ctx)
            .track_focus(&self.focus_handle)
            .on_drop(move |paths: &ExternalPaths, window, cx| {
                if !paths.0.is_empty() {
                    svc_drop.dispatch(AppCommand::OpenPaths(paths.0.to_vec()), Some(window), cx);
                }
            })
            .on_action(cx.listener(Self::on_next_frame))
            .on_action(cx.listener(Self::on_prev_frame))
            .on_action(cx.listener(Self::on_next_keyframe))
            .on_action(cx.listener(Self::on_prev_keyframe))
            .on_action(cx.listener(Self::on_next_problem))
            .on_action(cx.listener(Self::on_prev_problem))
            .on_action(
                cx.listener(|this, _: &NextInspectorRow, w, cx| this.step_inspector(true, w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PrevInspectorRow, w, cx| this.step_inspector(false, w, cx)),
            )
            .on_action(cx.listener(Self::on_toggle_review))
            .on_action(cx.listener(Self::on_toggle_filter_mode))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_toggle_live_bar))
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
            .on_action(cx.listener(Self::on_open_command_palette))
            .on_action(cx.listener(Self::on_quit))
            .size_full()
            .bg(colors::bg_canvas())
            .text_color(colors::text_primary())
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.top_bar.clone())
            .child(self.live_bar.clone())
            .child(self.filter_bar.clone())
            .child(self.timeline.clone())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(self.dock_area.clone()),
            )
            .child(self.status_bar.clone())
    }
}
