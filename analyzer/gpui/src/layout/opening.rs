//! The window opens before indexing. Mount the one workbench only when
//! there is a real source or an explicitly selected built-in example.
use std::path::PathBuf;

use analyzer_app::{AppCommand, TaskId};
use analyzer_core::IndexPhase;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, ExternalPaths, FocusHandle, Focusable,
    FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement as _, Styled, Subscription, Window, assets::IconName, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};

use super::{
    live_bar::LiveBar,
    workbench::{AnalyzerWorkbench, LayoutPreferences},
};
use crate::{
    actions::{DismissTransient, OpenFile, Quit, ToggleLiveBar},
    components::readout,
    design::colors,
    stores::{AppServices, AudioContextStore, EngineStore, ViewportStore},
};

pub struct AnalyzerWindow {
    services: AppServices,
    live_bar: Entity<LiveBar>,
    focus: FocusHandle,
    layout: Entity<LayoutPreferences>,
    workspace: Option<Entity<AnalyzerWorkbench>>,
    _observe: Subscription,
}

impl Focusable for AnalyzerWindow {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.workspace
            .as_ref()
            .map_or_else(|| self.focus.clone(), |w| w.read(cx).focus_handle(cx))
    }
}

impl AnalyzerWindow {
    pub fn new(paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let engine = cx.new(|_| EngineStore::new(vec![]));
        let services = AppServices {
            engine: engine.clone(),
            viewport: cx.new(|_| ViewportStore::default()),
            audio_context: cx.new(|cx| AudioContextStore::new(engine.clone(), cx)),
        };
        let live_bar = cx.new(|cx| LiveBar::new(services.clone(), window, cx));
        window.set_window_title("YAMS Analyzer");
        let mut displayed = None;
        let observe = cx.observe_in(&engine, window, move |this, store, w, cx| {
            let state = &store.read(cx).engine;
            let source = state.try_active_tab();
            let id = source.map(|tab| tab.id);
            if displayed != id {
                displayed = id;
                if let Some(tab) = source {
                    w.set_window_title(&format!("{} — YAMS Analyzer", tab.title));
                } else {
                    w.set_window_title("YAMS Analyzer");
                }
            }
            if source.is_none() {
                if this.workspace.take().is_some() {
                    this.services
                        .viewport
                        .update(cx, |v, _| *v = ViewportStore::default());
                    w.focus(&this.focus, cx);
                } else if !state.live_bar_open && this.live_bar.read(cx).is_focused(w, cx) {
                    w.focus(&this.focus, cx);
                }
            } else if this.workspace.is_none() {
                let workspace = cx.new(|cx| {
                    AnalyzerWorkbench::new(
                        this.services.clone(),
                        this.live_bar.clone(),
                        this.layout.clone(),
                        w,
                        cx,
                    )
                });
                w.focus(&workspace.read(cx).focus_handle(cx), cx);
                this.workspace = Some(workspace);
            } else {
                return;
            }
            cx.notify();
        });
        engine.update(cx, |store, cx| {
            store.start_background_tasks(cx);
            if !paths.is_empty() {
                store.dispatch(AppCommand::OpenPaths(paths), Some(window), cx);
            }
        });
        Self {
            services,
            live_bar,
            focus: cx.focus_handle(),
            layout: cx.new(LayoutPreferences::new),
            workspace: None,
            _observe: observe,
        }
    }
}

fn dispatch(engine: &Entity<EngineStore>, cmd: AppCommand, window: &mut Window, cx: &mut App) {
    engine.update(cx, |store, cx| store.dispatch(cmd, Some(window), cx));
}

fn action(engine: &Entity<EngineStore>, name: &'static str, cmd: AppCommand) -> Button {
    let store = engine.clone();
    let index = match &cmd {
        AppCommand::CancelOpen(task) => task.0 as usize,
        _ => 0,
    };
    Button::new((name, index))
        .small()
        .outline()
        .label(name)
        .on_click(move |_, w, cx| dispatch(&store, cmd.clone(), w, cx))
}

fn stage(phase: IndexPhase) -> String {
    match phase {
        IndexPhase::Opening => "Opening source…".to_owned(),
        IndexPhase::Reading { offset, bytes } => format!("Reading · {} / {} B", offset, bytes),
        IndexPhase::Packets { processed, count } => {
            format!("Reassembling packets · {processed} / {count}")
        }
        IndexPhase::Linking { processed, count } => {
            format!("Indexing records · {processed} / {count}")
        }
        IndexPhase::Diagnostics => "Checking stream diagnostics…".to_owned(),
        IndexPhase::Preparing => "Preparing timeline and records…".to_owned(),
    }
}

fn loading(engine: &Entity<EngineStore>, task: TaskId, cx: &App) -> Option<gpui::Div> {
    let store = engine.read(cx);
    let job = store.files.get(&task)?;
    let p = job.progress;
    let paths = store.engine.opening_paths(task)?;
    let file = paths
        .get(p.file)
        .and_then(|path| path.file_name())
        .map_or_else(
            || "Built-in example".into(),
            |name| name.to_string_lossy().into_owned(),
        );
    let count = paths.len();
    let name = if count > 1 {
        format!("{} / {count} · {file}", p.file + 1)
    } else {
        file
    };
    let partial = store
        .engine
        .tabs
        .iter()
        .find(|tab| tab.coverage.is_some_and(|c| c.task == Some(task)));
    let progress = stage(p.phase);
    Some(
        div()
            .flex()
            .items_center()
            .gap_3()
            .text_xs()
            .min_w_0()
            .w_full()
            .child(
                div()
                    .id(("open-progress", task.0 as usize))
                    .role(gpui::Role::Label)
                    .aria_label(format!("{name} · {progress}"))
                    .text_color(colors::accent())
                    .truncate()
                    .child(name),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(colors::text_secondary())
                    .child(progress),
            )
            .when_some(partial, |el, tab| {
                el.child(div().truncate().child(format!(
                    "Available through #{} · {} B",
                    tab.session.frames.len().saturating_sub(1),
                    tab.session.source.len()
                )))
            })
            .child(div().flex_1())
            .child(action(engine, "Cancel", AppCommand::CancelOpen(task)).xsmall()),
    )
}

pub(super) fn status(engine: &Entity<EngineStore>, cx: &App) -> Option<gpui::Div> {
    let store = engine.read(cx);
    let tab = store.active_tab();
    let mut bar = div()
        .w_full()
        .flex_none()
        .bg(colors::bg_surface())
        .border_b_1()
        .border_color(colors::border())
        .px_3()
        .py_1()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs()
        .text_color(colors::text_primary());
    let mut show = false;
    if let Some(info) = tab.coverage
        && info.task.is_none()
    {
        show = true;
        bar = bar.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().text_color(colors::warning()).child(format!(
                    "Partial recording · {} of {} B available · Export uses this prefix only",
                    tab.session.source.len(),
                    info.total_bytes
                )))
                .when_some(tab.source_path.clone(), |el, path| {
                    el.child(
                        action(engine, "Reopen file", AppCommand::OpenPaths(vec![path])).xsmall(),
                    )
                }),
        );
    }
    if let Some(target) = tab.requested_time {
        use analyzer_app::{Location, TimeMatch};
        show = true;
        let time = super::locate::clock(target.pts_ms);
        let (label, ready) = match tab.resolve_time(target) {
            TimeMatch::Nearest(id) => (
                format!(
                    "Ready · {time} · Track {} · Nearest record #{}",
                    target.track.0, id.0
                ),
                true,
            ),
            TimeMatch::Gap => (
                format!("Indexed · Audio gap at {time} · Track {}", target.track.0),
                true,
            ),
            TimeMatch::Indexing => (
                format!(
                    "Waiting for {time} · Track {} · Your position will stay here",
                    target.track.0
                ),
                false,
            ),
            _ => (
                format!(
                    "{time} lies outside the indexed part of track {}",
                    target.track.0
                ),
                false,
            ),
        };
        bar = bar.child(
            div()
                .flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_color(if ready {
                            colors::accent()
                        } else {
                            colors::text_secondary()
                        })
                        .truncate()
                        .child(label),
                )
                .when(ready, |el| {
                    el.child(
                        action(
                            engine,
                            "Go to time",
                            AppCommand::Locate(Location::Time(target)),
                        )
                        .xsmall(),
                    )
                })
                .child(
                    action(engine, "Clear target", AppCommand::DismissTimeRequest)
                        .ghost()
                        .xsmall(),
                ),
        );
    }
    for task in store.files.keys() {
        show = true;
        bar = bar.children(loading(engine, *task, cx));
    }
    if !store.engine.retry_paths().is_empty()
        && store.engine.status_message.as_ref().is_some_and(|s| s.1)
    {
        show = true;
        bar = bar.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child("Some files could not be opened")
                .child(
                    action(
                        engine,
                        "Retry failed files",
                        AppCommand::OpenPaths(store.engine.retry_paths().to_vec()),
                    )
                    .xsmall(),
                )
                .child(
                    action(engine, "Dismiss", AppCommand::ClearStatus)
                        .ghost()
                        .xsmall(),
                ),
        );
    }
    show.then_some(bar)
}

impl Render for AnalyzerWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(workspace) = &self.workspace {
            return workspace.clone().into_any_element();
        }
        self.start_page(cx)
    }
}

impl AnalyzerWindow {
    fn toggle_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.services
            .dispatch(AppCommand::ToggleLiveBar, Some(window), cx);
        if self.services.engine.read(cx).engine.live_bar_open {
            self.live_bar
                .update(cx, |bar, cx| bar.focus_input(window, cx));
        } else {
            window.focus(&self.focus, cx);
        }
    }

    fn source_actions(&self, live: bool, cx: &Context<Self>) -> gpui::Div {
        let engine = &self.services.engine;
        let paths = engine.read(cx).engine.retry_paths();
        let hint = "Drop recordings or packet captures here. Each source opens in its own tab.";
        let buttons = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .items_center()
            .when(!paths.is_empty(), |row| {
                row.child(action(
                    engine,
                    "Retry",
                    AppCommand::OpenPaths(paths.to_vec()),
                ))
            })
            .child(
                action(engine, "Open files…", AppCommand::RequestOpenFileDialog)
                    .icon(IconName::FolderOpen)
                    .tooltip("Open one or more recordings or captures · ⌘O")
                    .primary(),
            )
            .when(!live, |row| {
                row.child(
                    Button::new("start-live")
                        .small()
                        .outline()
                        .icon(IconName::Radio)
                        .label("Open stream…")
                        .tooltip("Connect to an HTTP-FLV, RTMP, RTSP or MoQ source · ⌘L")
                        .on_click(cx.listener(|this, _, w, cx| this.toggle_live(w, cx))),
                )
            });

        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                readout("drop-source", hint)
                    .text_sm()
                    .text_color(colors::text_secondary())
                    .child(hint),
            )
            .child(buttons)
            .when(!live, |el| el.child(example_row(engine)))
    }

    fn start_page(&self, cx: &Context<Self>) -> AnyElement {
        let store = self.services.engine.read(cx);
        let opening = !store.files.is_empty();
        let message = store.engine.status_message.as_ref();
        let failed = message.is_some_and(|m| m.1);
        let live = store.engine.live_bar_open;
        let heading = if opening {
            "Opening media"
        } else if store.engine.live_start_pending() {
            "Connecting to stream…"
        } else if failed {
            "Unable to open source"
        } else {
            "Choose a source"
        };
        let start = self.services.engine.clone();
        let drop_target = self.services.engine.clone();
        div()
            .size_full()
            .key_context("AnalyzerWorkbench editing=false shortcuts=true")
            .track_focus(&self.focus)
            .on_action(move |_: &OpenFile, w, cx| {
                dispatch(&start, AppCommand::RequestOpenFileDialog, w, cx)
            })
            .on_action(cx.listener(|this, _: &ToggleLiveBar, w, cx| this.toggle_live(w, cx)))
            .on_action(cx.listener(|this, _: &DismissTransient, w, cx| {
                if this.services.engine.read(cx).engine.live_bar_open {
                    this.toggle_live(w, cx);
                }
            }))
            .on_action(|_: &Quit, _, cx| cx.quit())
            .on_drop(move |files: &ExternalPaths, w, cx| {
                if !files.0.is_empty() {
                    dispatch(&drop_target, AppCommand::OpenPaths(files.0.to_vec()), w, cx);
                }
            })
            .bg(colors::deck())
            .text_color(colors::text_primary())
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .child(
                div()
                    .id("source-picker")
                    .flex()
                    .flex_col()
                    .gap_3()
                    .w_full()
                    .max_w(px(720.))
                    .min_h_0()
                    .overflow_y_scroll()
                    .drag_over::<ExternalPaths>(|style, _, _, _| {
                        style
                            .border_color(colors::accent())
                            .bg(colors::accent_dim())
                    })
                    .rounded_lg()
                    .p_5()
                    .border_1()
                    .border_color(colors::border())
                    .bg(colors::bg_panel())
                    .child(
                        div()
                            .text_sm()
                            .text_color(colors::accent())
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("YAMS   /   ANALYZER"),
                    )
                    .child(
                        readout("source-heading", heading)
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(heading),
                    )
                    .children(
                        store
                            .files
                            .keys()
                            .filter_map(|id| loading(&self.services.engine, *id, cx)),
                    )
                    .when_some(message, |el, (text, error)| {
                        el.child(
                            readout("source-message", text.clone())
                                .text_sm()
                                .text_color(if *error {
                                    colors::danger()
                                } else {
                                    colors::text_secondary()
                                })
                                .child(text.clone()),
                        )
                    })
                    .when(live, |el| el.child(self.live_bar.clone()))
                    .when(!opening, |el| el.child(self.source_actions(live, cx))),
            )
            .into_any_element()
    }
}

fn example_row(engine: &Entity<EngineStore>) -> gpui::Div {
    let title = "HTTP-FLV example";
    let description = "Trace a timestamp rollback and a truncated NAL unit. Turn on Guide for explanations as you inspect the stream.";
    div()
        .mt_1()
        .pt_4()
        .border_t_1()
        .border_color(colors::border())
        .flex()
        .items_center()
        .gap_4()
        .child(
            readout("example-description", format!("{title} · {description}"))
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                .child(
                    div()
                        .text_xs()
                        .text_color(colors::text_secondary())
                        .child(description),
                ),
        )
        .child(action(engine, "Open example", AppCommand::OpenExample).icon(IconName::BookOpen))
}
