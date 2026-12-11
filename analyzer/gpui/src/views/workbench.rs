use std::path::PathBuf;

use analyzer_core::AnalysisSession;
use analyzer_decode::ChannelView;
use gpui::{
    AppContext as _, Context, Entity, ExternalPaths, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Render, Styled, Subscription, Window, div, px,
};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};

use crate::{
    actions::{
        ClearMarks, ClearSelection, ExportReport, ExportSlice, FocusFilter, MarkIn, MarkOut,
        NextFrame, NextKeyframe, NextProblem, OpenFile, PrevFrame, PrevKeyframe, PrevProblem, Quit,
        ResetZoom, SelectChannelRgb, SelectChannelU, SelectChannelV, SelectChannelY,
        ToggleFilterMode, ToggleHistogram, ToggleLiveBar, ToggleReviewMode, ZoomIn, ZoomOut,
    },
    state::{FilterPreset, WorkspaceMode, WorkspaceState},
    theme::colors,
    views::{
        CanvasPanel, FilterBar, FrameListPanel, InspectorPanel, LiveBar, StatusBar, TimelinePanel,
        TopBar, TopBarEvent,
    },
};

pub struct AnalyzerWorkbench {
    store: Entity<WorkspaceState>,
    focus_handle: FocusHandle,
    top_bar: Entity<TopBar>,
    live_bar: Entity<LiveBar>,
    filter_bar: Entity<FilterBar>,
    timeline: Entity<TimelinePanel>,
    frame_list: Entity<FrameListPanel>,
    canvas: Entity<CanvasPanel>,
    inspector: Entity<InspectorPanel>,
    status_bar: Entity<StatusBar>,
    _subscriptions: Vec<Subscription>,
}

impl AnalyzerWorkbench {
    pub fn new(
        initial_sessions: Vec<(String, Option<PathBuf>, AnalysisSession)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = cx.new(|_| WorkspaceState::new(initial_sessions));
        let top_bar = cx.new(|cx| TopBar::new(store.clone(), cx));
        let live_bar = cx.new(|cx| LiveBar::new(store.clone(), window, cx));
        let filter_bar = cx.new(|cx| FilterBar::new(store.clone(), window, cx));
        let timeline = cx.new(|cx| TimelinePanel::new(store.clone(), cx));
        let frame_list = cx.new(|cx| FrameListPanel::new(store.clone(), cx));
        let canvas = cx.new(|cx| CanvasPanel::new(store.clone(), cx));
        let inspector = cx.new(|cx| InspectorPanel::new(store.clone(), cx));
        let status_bar = cx.new(|cx| StatusBar::new(store.clone(), cx));

        let sub_store = cx.observe(&store, |_, _, cx| cx.notify());
        let sub_top_bar = cx.subscribe_in(&top_bar, window, Self::on_top_bar_event);

        Self {
            store,
            focus_handle: cx.focus_handle(),
            top_bar,
            live_bar,
            filter_bar,
            timeline,
            frame_list,
            canvas,
            inspector,
            status_bar,
            _subscriptions: vec![sub_store, sub_top_bar],
        }
    }

    fn toggle_live_bar_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.store.update(cx, |s, cx| {
            s.live_bar_open = !s.live_bar_open;
            if !s.live_bar_open {
                s.editing_input = false;
            }
            cx.notify();
            s.live_bar_open
        });
        if open {
            self.live_bar
                .update(cx, |bar, cx| bar.focus_input(window, cx));
        } else {
            window.focus(&self.focus_handle, cx);
        }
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
        }
    }

    fn on_next_frame(&mut self, _: &NextFrame, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().step_frame(1, window);
            cx.notify();
        });
    }

    fn on_prev_frame(&mut self, _: &PrevFrame, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().step_frame(-1, window);
            cx.notify();
        });
    }

    fn on_next_keyframe(&mut self, _: &NextKeyframe, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().step_keyframe(true, window);
            cx.notify();
        });
    }

    fn on_prev_keyframe(&mut self, _: &PrevKeyframe, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().step_keyframe(false, window);
            cx.notify();
        });
    }

    fn on_next_problem(&mut self, _: &NextProblem, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().step_problem(true, window);
            cx.notify();
        });
    }

    fn on_prev_problem(&mut self, _: &PrevProblem, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().step_problem(false, window);
            cx.notify();
        });
    }

    fn on_toggle_review(&mut self, _: &ToggleReviewMode, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.toggle_mode();
            cx.notify();
        });
    }

    fn on_toggle_filter_mode(
        &mut self,
        _: &ToggleFilterMode,
        _w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().toggle_filter_mode();
            cx.notify();
        });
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

    fn on_open_file(&mut self, _: &OpenFile, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.prompt_open_file(cx));
    }

    fn on_export_slice(&mut self, _: &ExportSlice, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.prompt_export_slice(cx));
    }

    fn on_export_report(&mut self, _: &ExportReport, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.prompt_export_report(cx));
    }

    fn on_mark_in(&mut self, _: &MarkIn, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().set_mark_in();
            cx.notify();
        });
    }

    fn on_mark_out(&mut self, _: &MarkOut, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().set_mark_out();
            cx.notify();
        });
    }

    fn on_clear_marks(&mut self, _: &ClearMarks, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().clear_marks();
            cx.notify();
        });
    }

    fn on_zoom_in(&mut self, _: &ZoomIn, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().adjust_zoom(1.25);
            cx.notify();
        });
    }

    fn on_zoom_out(&mut self, _: &ZoomOut, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().adjust_zoom(1.0 / 1.25);
            cx.notify();
        });
    }

    fn on_reset_zoom(&mut self, _: &ResetZoom, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().set_zoom(1.0);
            cx.notify();
        });
    }

    fn on_chan_rgb(&mut self, _: &SelectChannelRgb, w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().set_channel_view(ChannelView::Rgb, w);
            cx.notify();
        });
    }

    fn on_chan_y(&mut self, _: &SelectChannelY, w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().set_channel_view(ChannelView::LumaY, w);
            cx.notify();
        });
    }

    fn on_chan_u(&mut self, _: &SelectChannelU, w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().set_channel_view(ChannelView::ChromaU, w);
            cx.notify();
        });
    }

    fn on_chan_v(&mut self, _: &SelectChannelV, w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            s.active_tab_mut().set_channel_view(ChannelView::ChromaV, w);
            cx.notify();
        });
    }

    fn on_toggle_hist(&mut self, _: &ToggleHistogram, _w: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            let tab = s.active_tab_mut();
            tab.show_histogram = !tab.show_histogram;
            cx.notify();
        });
    }

    fn on_clear(&mut self, _: &ClearSelection, window: &mut Window, cx: &mut Context<Self>) {
        let was_editing = self.store.read(cx).editing_input;
        if was_editing {
            self.store.update(cx, |s, cx| {
                s.editing_input = false;
                cx.notify();
            });
            window.focus(&self.focus_handle, cx);
            return;
        }
        self.store.update(cx, |s, cx| {
            if s.live_bar_open {
                s.live_bar_open = false;
            } else {
                let tab = s.active_tab_mut();
                tab.set_filter_preset(FilterPreset::None);
                tab.quick_filter = Default::default();
                tab.recompute_visible_frames();
                s.bump_filter_sync();
            }
            cx.notify();
        });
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (mode, editing_input) = {
            let s = self.store.read(cx);
            (s.mode, s.editing_input)
        };
        let key_ctx = if editing_input {
            "AnalyzerWorkbench editing=true"
        } else {
            "AnalyzerWorkbench editing=false"
        };

        let store_drop = self.store.clone();
        let body = match mode {
            WorkspaceMode::Workbench => h_resizable("workbench-split")
                .child(
                    resizable_panel()
                        .size(px(360.))
                        .size_range(px(220.)..px(640.))
                        .flex_none()
                        .child(self.frame_list.clone()),
                )
                .child(resizable_panel().child(self.canvas.clone()))
                .child(
                    resizable_panel()
                        .size(px(500.))
                        .size_range(px(320.)..px(860.))
                        .flex_none()
                        .child(self.inspector.clone()),
                )
                .into_any_element(),
            WorkspaceMode::Review => self.canvas.clone().into_any_element(),
        };

        div()
            .key_context(key_ctx)
            .track_focus(&self.focus_handle)
            .on_drop(move |paths: &ExternalPaths, window, cx| {
                if !paths.0.is_empty() {
                    store_drop.update(cx, |s, cx| {
                        s.open_paths(paths.0.to_vec(), Some(window));
                        cx.notify();
                    });
                }
            })
            .on_action(cx.listener(Self::on_next_frame))
            .on_action(cx.listener(Self::on_prev_frame))
            .on_action(cx.listener(Self::on_next_keyframe))
            .on_action(cx.listener(Self::on_prev_keyframe))
            .on_action(cx.listener(Self::on_next_problem))
            .on_action(cx.listener(Self::on_prev_problem))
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
                    .child(body),
            )
            .child(self.status_bar.clone())
    }
}
