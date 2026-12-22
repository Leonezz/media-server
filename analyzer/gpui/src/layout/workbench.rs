mod preferences;
mod views;

pub(super) use preferences::open_preferences;
pub(super) use views::LayoutPreferences;

use super::{
    filter_bar::FilterBar,
    live_bar::LiveBar,
    status_bar::StatusBar,
    system::SystemStatus,
    top_bar::{TopBar, TopBarEvent},
};

use std::{cell::Cell, rc::Rc};

use analyzer_app::AnalysisView;
use analyzer_app::{AppCommand, InspectorTab};
use analyzer_decode::ChannelView;
use gpui::{
    AppContext as _, Context, Entity, ExternalPaths, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Render, Styled, Subscription, Window, div, px,
};
use gpui_kit::component::{
    WindowExt as _,
    command::{Command, CommandGroup, CommandItem, CommandState},
};
use rust_i18n::t;

use crate::{
    actions::{
        ClearRange, ClearRecordFilter, ClearSelection, CloseSource, DismissTransient, ExportReport,
        ExportSlice, FocusFilter, GoTo, GoToByte, HistoryBack, HistoryForward, NextFrame,
        NextInspectorRow, NextKeyframe, NextPosition, NextProblem, NextRegion, OpenCommandPalette,
        OpenFile, PrevFrame, PrevInspectorRow, PrevKeyframe, PrevProblem, PrevRegion, ResetZoom,
        SelectChannelRgb, SelectChannelU, SelectChannelV, SelectChannelY, ShowAudio, ShowBitstream,
        ShowOverview, ShowTiming, ShowVideo, ToggleFilterMode, ToggleFocus, ToggleGuide,
        ToggleHistogram, ToggleLiveBar, TogglePosition, ToggleSingleKeys, ZoomIn, ZoomOut,
    },
    design::colors,
    platform::preferences::DesktopSettings,
    stores::{AppServices, EngineStore},
    views::bitstream::BitstreamView,
    widgets::{
        inspector::MediaInspector, records::RecordList, stage::MediaStage, timeline::Timeline,
    },
};

pub struct AnalyzerWorkbench {
    services: AppServices,
    focus_handle: FocusHandle,
    top_bar: Entity<TopBar>,
    live_bar: Entity<LiveBar>,
    filter_bar: Entity<FilterBar>,
    timeline: Entity<Timeline>,
    records: Entity<RecordList>,
    stage: Entity<MediaStage>,
    inspector: Entity<MediaInspector>,
    bitstream: Entity<BitstreamView>,
    views: views::ViewShell,
    status_bar: Entity<StatusBar>,
    _subscriptions: Vec<Subscription>,
}

impl AnalyzerWorkbench {
    pub(super) fn new(
        services: AppServices,
        live_bar: Entity<LiveBar>,
        system: Entity<SystemStatus>,
        layout: Entity<LayoutPreferences>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let previews = cx.observe(&services.previews, |_, _, cx| cx.notify());
        let top_bar = cx.new(|cx| TopBar::new(services.clone(), cx));
        let filter_bar = cx.new(|cx| FilterBar::new(services.clone(), window, cx));
        let timeline = cx.new(|cx| Timeline::new(services.clone(), cx));
        let records = cx.new(|cx| RecordList::new(services.clone(), cx));
        let stage = cx.new(|cx| MediaStage::new(services.clone(), cx));
        let inspector = cx.new(|cx| MediaInspector::new(services.clone(), cx));
        let splits = layout.read(cx).bitstream.clone();
        let bitstream = cx.new(|cx| BitstreamView::new(services.clone(), splits, cx));
        let status_bar = cx.new(|cx| StatusBar::new(services.clone(), system, cx));

        let location = |store: &EngineStore| {
            let tab = store.active_tab();
            (
                tab.id,
                tab.analysis_view,
                tab.media_gap(),
                tab.video_focus.probe,
                store.engine.secondary_tab().is_some(),
            )
        };
        let mut current = location(services.engine.read(cx));
        let sub_engine = cx.observe_in(&services.engine, window, move |this, store, window, cx| {
            let store = store.read(cx);
            if store.engine.tabs.is_empty() {
                return;
            }
            let next = location(store);
            let live_bar_open = store.engine.live_bar_open;
            let changed = (next.0, next.1) != (current.0, current.1);
            // Replacing the contents of the same view can also unmount the
            // focused control (e.g. a channel button when recalling a gap).
            let replaced = changed || next.2 != current.2 || next.4 != current.4;
            // Timing hosts cross-source previews in the inspector. Reveal
            // that region once on entering comparison, including in drawers.
            let reveal_pair = next.1 == AnalysisView::Timing && next.4 && (!current.4 || changed);
            // Reveal the inline reconstruction once per new lock. A later
            // decode or replay must not reopen a drawer the user dismissed.
            let reveal_probe =
                next.1 == AnalysisView::Video && !next.4 && next.3.is_some() && next.3 != current.3;
            current = next;
            if changed {
                this.services
                    .viewport
                    .update(cx, |vp, _| vp.timeline_gesture = None);
                this.timeline
                    .update(cx, |timeline, cx| timeline.cancel_time_drag(cx));
                this.views.reset_transient();
            }
            if reveal_pair || reveal_probe {
                this.views.reveal_panel(
                    next.1,
                    crate::design::layout::Panel::Inspector,
                    window.viewport_size().width,
                    cx,
                );
            }
            // A track or diagnostic button can disappear as a result of its
            // own action. Move focus before its subtree is unmounted, without
            // interrupting a dialog, live URL or a filter that remains visible.
            let live = this.live_bar.read(cx).is_focused(window, cx);
            let filter = this.filter_bar.read(cx).is_focused(window, cx);
            let focus = if live {
                !live_bar_open
            } else if filter || this.records.focus_handle(cx).is_focused(window) {
                changed
            } else {
                replaced && !window.has_focused_input(cx)
            };
            if focus && !window.has_active_dialog(cx) {
                window.focus(&this.focus_handle, cx);
            }
            cx.notify();
        });
        let browse = cx.subscribe_in(
            &services.engine,
            window,
            |this, store, event: &crate::stores::engine_store::RecordsRequested, window, cx| {
                let Some(tab) = store.read(cx).engine.try_active_tab() else {
                    return;
                };
                if tab.id == event.0 && tab.analysis_view == AnalysisView::Timing {
                    this.views.reveal_panel(
                        tab.analysis_view,
                        crate::design::layout::Panel::Records,
                        window.viewport_size().width,
                        cx,
                    );
                    window.focus(&this.records.focus_handle(cx), cx);
                    cx.notify();
                }
            },
        );
        let sub_top_bar = cx.subscribe_in(&top_bar, window, Self::on_top_bar_event);

        Self {
            services,
            focus_handle: cx.focus_handle(),
            top_bar,
            live_bar,
            filter_bar,
            timeline,
            records,
            stage,
            inspector,
            bitstream,
            views: views::ViewShell::new(layout, cx),
            status_bar,
            _subscriptions: vec![sub_engine, sub_top_bar, browse, previews],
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

    fn on_top_bar_event(
        &mut self,
        _emitter: &Entity<TopBar>,
        event: &TopBarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TopBarEvent::Guide => self.toggle_guide(cx),
            TopBarEvent::Keyboard => self.open_keyboard(window, cx),
            TopBarEvent::ToggleLiveBar => self.toggle_live_bar_and_focus(window, cx),
            TopBarEvent::OpenCommandPalette => self.open_command_palette(window, cx),
            TopBarEvent::ShowProblems(id) => {
                // A problem badge may belong to a background session.
                if self.services.engine.read(cx).active_tab().id != *id {
                    self.services
                        .dispatch(AppCommand::SwitchTab(*id), Some(window), cx);
                }
                self.services
                    .dispatch(AppCommand::ClearProblemGroupFilter, Some(window), cx);
                self.show_view(AnalysisView::Bitstream, window, cx);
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
        let focus = self.focus_handle.clone();
        let initial_focus = Cell::new(true);
        let sections = crate::actions::palette(cx.global::<DesktopSettings>().single_keys);
        let mut groups = Vec::new();
        let mut targets = Vec::new();
        for (heading, entries) in sections {
            let mut group = CommandGroup::new().label(heading);
            let mut actions = Vec::new();
            for entry in entries {
                let hint = window.keystroke_text_for(entry.action.as_ref(), cx);
                let label = if hint == entry.action.name() {
                    entry.label.into()
                } else {
                    format!("{}    {hint}", entry.label)
                };
                group = group.item(
                    CommandItem::new()
                        .label(label)
                        .icon(entry.icon)
                        .keywords(entry.keywords.iter().copied()),
                );
                actions.push(entry.action);
            }
            groups.push(group);
            targets.push(actions);
        }
        let targets = Rc::new(targets);
        let services = self.services.clone();
        // Resolve only on query changes, never for every redraw of the video
        // or live timeline. Keep stable section indices for static commands.
        let suggestions = cx.new(|_| None::<Rc<super::locate::QuickMatches>>);
        window.open_dialog(cx, move |dialog, window, cx| {
            if initial_focus.replace(false) {
                cmd_state.focus_handle(cx).focus(window, cx);
            }
            let engine = services.engine.clone();
            let matches = suggestions.read(cx).clone();
            let results = suggestions.clone();
            let mut command = Command::new(&cmd_state)
                .bordered(false)
                .highlight_matches(true)
                .aria_label(t!("workspace_commands"))
                .placeholder(t!("workbench_search"))
                .empty(|_, _, _| div().p_3().child(t!("workbench_empty")))
                .on_query(move |query, window, cx| {
                    let found = engine
                        .read(cx)
                        .engine
                        .try_active_tab()
                        .and_then(|tab| super::locate::QuickMatches::search(tab, query));
                    results.update(cx, |state, cx| {
                        *state = found.map(Rc::new);
                        cx.notify();
                    });
                    window.refresh();
                });
            for group in &groups {
                command = command.group(group.clone());
            }
            if let Some(matches) = &matches {
                command = command.group(matches.group());
            }
            let targets = targets.clone();
            let focus = focus.clone();
            let services = services.clone();
            let state = cmd_state.downgrade();
            // CommandItem::action sends to the focused modal. Handle confirmation
            // exactly once, routing the original (unfiltered) row to the workbench.
            let command = command.on_confirm(move |ix, window, cx| {
                if ix.section == targets.len() {
                    let Some(state) = state.upgrade() else {
                        return;
                    };
                    let query = state.read(cx).query(cx);
                    let location = services
                        .engine
                        .read(cx)
                        .engine
                        .try_active_tab()
                        .and_then(|tab| matches.as_ref()?.resolve(tab, &query, ix.row));
                    if let Some(location) = location {
                        window.close_dialog(cx);
                        focus.focus(window, cx);
                        services.dispatch(AppCommand::Locate(location), Some(window), cx);
                    }
                } else if let Some(action) =
                    targets.get(ix.section).and_then(|rows| rows.get(ix.row))
                {
                    window.close_dialog(cx);
                    focus.focus(window, cx);
                    focus.dispatch_action(action.as_ref(), window, cx);
                }
            });

            dialog
                .w(px(560.) * crate::design::current().text_size.factor())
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

    fn move_cursor(
        &self,
        horizontal: bool,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.records.focus_handle(cx).is_focused(window) {
            if let Some(command) = self
                .records
                .update(cx, |list, cx| list.cursor_command(horizontal, forward, cx))
            {
                self.services.dispatch(command, Some(window), cx);
            }
            return;
        }
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let step = if forward { 1 } else { -1 };
        let component = self.bitstream.read(cx);
        let in_tree = component.focus_handle(cx).contains_focused(window, cx);
        let command = if !matches!(
            tab.analysis_view,
            AnalysisView::Bitstream | AnalysisView::Timing
        ) || !in_tree
        {
            AppCommand::StepFrame(step)
        } else if tab.analysis_view == AnalysisView::Bitstream
            && tab.inspector_tab == InspectorTab::Problems
        {
            AppCommand::StepProblem { forward }
        } else if component.hex_focus.contains_focused(window, cx) {
            let delta = if horizontal {
                step
            } else {
                step * component.bytes_per_row()
            };
            let Some(offset) = tab.adjacent_display_byte(delta) else {
                return;
            };
            AppCommand::SelectDisplayByte(offset)
        } else if horizontal {
            AppCommand::MoveWithinTree { expand: forward }
        } else {
            AppCommand::StepSyntaxNode { forward }
        };
        self.services.dispatch(command, Some(window), cx);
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
        self.views.state.filter_open = true;
        self.views.state.focus_only = false;
        self.views.state.drawer = None;
        self.filter_bar
            .update(cx, |bar, cx| bar.focus_input(window, cx));
        cx.notify();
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

    fn on_clear_range(&mut self, _: &ClearRange, w: &mut Window, cx: &mut Context<Self>) {
        self.services.dispatch(AppCommand::ClearRange, Some(w), cx);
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

    fn on_dismiss(&mut self, _: &DismissTransient, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            cx.propagate();
            return;
        }
        if self
            .timeline
            .update(cx, |timeline, cx| timeline.cancel_time_drag(cx))
        {
            return;
        }
        if self.services.viewport.read(cx).timeline_gesture.is_some() {
            self.services.viewport.update(cx, |vp, cx| {
                vp.timeline_gesture = None;
                cx.notify();
            });
            return;
        }
        if self.filter_bar.read(cx).is_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
            return;
        }
        let store = self.services.engine.read(cx);
        if store.engine.overlay != analyzer_app::OverlayState::None || store.engine.live_bar_open {
            self.services
                .dispatch(AppCommand::ClearSelection, Some(window), cx);
            window.focus(&self.focus_handle, cx);
        } else if self.views.dismiss_drawer() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        } else if self
            .services
            .audio_context
            .read(cx)
            .playback_status()
            .is_some()
        {
            self.services
                .audio_context
                .update(cx, |audio, cx| audio.stop(cx));
        } else if self.views.dismiss() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        } else {
            cx.propagate();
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
        let editing_input = window.has_active_dialog(cx)
            || window.has_focused_input(cx)
            || self.filter_bar.read(cx).is_focused(window, cx)
            || self.live_bar.read(cx).is_focused(window, cx);
        let key_ctx = if editing_input {
            "AnalyzerWorkbench editing=true shortcuts=false"
        } else if cx.global::<DesktopSettings>().single_keys {
            "AnalyzerWorkbench editing=false shortcuts=true"
        } else {
            "AnalyzerWorkbench editing=false shortcuts=false"
        };

        let svc_drop = self.services.clone();
        // A temporary drawer must not reappear after the user returns to a
        // narrow size, or intercept Escape when it is no longer mounted.
        let active = self.services.engine.read(cx).active_tab().analysis_view;
        self.views.state.drawer = self
            .views
            .visible(active, window.viewport_size().width, cx)
            .drawer;
        let body = self.render_workspace(window, cx);

        div()
            .key_context(key_ctx)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, w, cx| {
                // Ignore key repeat and composition. Focused controls and
                // text editors keep Space for their normal behavior.
                if ev.keystroke.key == "space"
                    && !ev.keystroke.modifiers.modified()
                    && !ev.is_held
                    && !ev.prefer_character_input
                    && !w.has_active_dialog(cx)
                    && !w.has_focused_input(cx)
                    && cx.global::<DesktopSettings>().single_keys
                    && (this.focus_handle.is_focused(w)
                        || this.stage.focus_handle(cx).is_focused(w)
                        || this.services.audio_context.read(cx).focus.is_focused(w))
                    && match this.services.engine.read(cx).active_tab().analysis_view {
                        AnalysisView::Video => this
                            .services
                            .video_preview
                            .update(cx, crate::stores::VideoPreview::toggle),
                        AnalysisView::Audio => this
                            .services
                            .audio_context
                            .update(cx, crate::stores::AudioContextStore::toggle_playback),
                        _ => false,
                    }
                {
                    cx.stop_propagation();
                }
            }))
            .on_drop(move |paths: &ExternalPaths, window, cx| {
                if !paths.0.is_empty() {
                    svc_drop.dispatch(AppCommand::OpenPaths(paths.0.to_vec()), Some(window), cx);
                }
            })
            .on_action(cx.listener(|this, _: &GoTo, w, cx| {
                super::locate::open(this.services.clone(), false, w, cx)
            }))
            .on_action(cx.listener(|this, _: &GoToByte, w, cx| {
                super::locate::open(this.services.clone(), true, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ShowOverview, w, cx| {
                this.show_view(AnalysisView::Overview, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ShowTiming, w, cx| {
                this.show_view(AnalysisView::Timing, w, cx)
            }))
            .on_action(cx.listener(|this, _: &ShowBitstream, w, cx| {
                this.show_view(AnalysisView::Bitstream, w, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ShowVideo, w, cx| {
                    this.show_view(AnalysisView::Video, w, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ShowAudio, w, cx| {
                    this.show_view(AnalysisView::Audio, w, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleFocus, w, cx| this.toggle_focus(w, cx)))
            .on_action(
                cx.listener(|this, _: &crate::actions::KeyboardHelp, w, cx| {
                    this.open_keyboard(w, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ToggleGuide, _, cx| this.toggle_guide(cx)))
            .on_action(cx.listener(|this, _: &NextRegion, w, cx| this.focus_region(true, w, cx)))
            .on_action(cx.listener(|this, _: &PrevRegion, w, cx| this.focus_region(false, w, cx)))
            .on_action(cx.listener(|this, _: &HistoryBack, w, cx| {
                this.services
                    .dispatch(AppCommand::NavigateBack, Some(w), cx)
            }))
            .on_action(cx.listener(|this, _: &HistoryForward, w, cx| {
                this.services
                    .dispatch(AppCommand::NavigateForward, Some(w), cx)
            }))
            .on_action(cx.listener(|this, _: &TogglePosition, w, cx| {
                this.services
                    .dispatch(AppCommand::TogglePositionMark, Some(w), cx)
            }))
            .on_action(cx.listener(|this, _: &NextPosition, w, cx| {
                this.services
                    .dispatch(AppCommand::NextPositionMark, Some(w), cx)
            }))
            .on_action(cx.listener(|this, _: &crate::actions::CursorRight, w, cx| {
                this.move_cursor(true, true, w, cx)
            }))
            .on_action(cx.listener(|this, _: &crate::actions::CursorLeft, w, cx| {
                this.move_cursor(true, false, w, cx)
            }))
            .on_action(cx.listener(Self::on_next_frame))
            .on_action(cx.listener(Self::on_prev_frame))
            .on_action(cx.listener(Self::on_next_keyframe))
            .on_action(cx.listener(Self::on_prev_keyframe))
            .on_action(cx.listener(Self::on_next_problem))
            .on_action(cx.listener(Self::on_prev_problem))
            .on_action(
                cx.listener(|this, _: &NextInspectorRow, w, cx| {
                    this.move_cursor(false, true, w, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &PrevInspectorRow, w, cx| {
                this.move_cursor(false, false, w, cx)
            }))
            .on_action(cx.listener(Self::on_toggle_filter_mode))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_toggle_live_bar))
            .on_action(cx.listener(Self::on_open_file))
            .on_action(cx.listener(|this, _: &CloseSource, w, cx| {
                let id = this.services.engine.read(cx).engine.active_tab;
                this.services
                    .dispatch(AppCommand::CloseTab(id), Some(w), cx);
            }))
            .on_action(cx.listener(Self::on_export_slice))
            .on_action(cx.listener(Self::on_export_report))
            .on_action(cx.listener(|this, _: &ClearRecordFilter, w, cx| {
                this.services.dispatch(AppCommand::ClearFilter, Some(w), cx)
            }))
            .on_action(cx.listener(|_, _: &ToggleSingleKeys, _, cx| {
                DesktopSettings::change(cx, |prefs| prefs.single_keys = !prefs.single_keys);
            }))
            .on_action(cx.listener(Self::on_clear_range))
            .on_action(cx.listener(Self::on_zoom_in))
            .on_action(cx.listener(Self::on_zoom_out))
            .on_action(cx.listener(Self::on_reset_zoom))
            .on_action(cx.listener(Self::on_chan_rgb))
            .on_action(cx.listener(Self::on_chan_y))
            .on_action(cx.listener(Self::on_chan_u))
            .on_action(cx.listener(Self::on_chan_v))
            .on_action(cx.listener(Self::on_toggle_hist))
            .on_action(cx.listener(Self::on_dismiss))
            .on_action(cx.listener(|this, _: &ClearSelection, w, cx| {
                this.services
                    .dispatch(AppCommand::ClearSelection, Some(w), cx)
            }))
            .on_action(cx.listener(Self::on_open_command_palette))
            .size_full()
            .bg(colors::bg_canvas())
            .text_size(crate::design::metrics().font)
            .text_color(colors::text_primary())
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(self.top_bar.clone())
            .children(super::opening::status(&self.services.engine, cx))
            .child(self.live_bar.clone())
            .child(body)
            .child(self.status_bar.clone())
    }
}
