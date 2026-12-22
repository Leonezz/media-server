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
    Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
};
use rust_i18n::t;

use super::{
    live_bar::LiveBar,
    system::SystemStatus,
    workbench::{AnalyzerWorkbench, LayoutPreferences},
};
use crate::{
    actions::{DismissTransient, OpenFile, ToggleLiveBar},
    components::readout,
    design::colors,
    stores::{AppServices, AudioContextStore, EngineStore, ViewportStore},
};

pub struct AnalyzerWindow {
    services: AppServices,
    system: Entity<SystemStatus>,
    live_bar: Entity<LiveBar>,
    focus: FocusHandle,
    layout: Entity<LayoutPreferences>,
    workspace: Option<Entity<AnalyzerWorkbench>>,
    _subscriptions: [Subscription; 3],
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
        let viewport = cx.new(|_| ViewportStore::default());
        let services = AppServices {
            engine: engine.clone(),
            viewport: viewport.clone(),
            previews: cx
                .new(|cx| crate::stores::previews::Previews::new(engine.clone(), viewport, cx)),
            audio_context: cx.new(|cx| AudioContextStore::new(engine.clone(), cx)),
            video_preview: cx.new(|cx| crate::stores::VideoPreview::new(engine.clone(), cx)),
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
                    w.close_all_dialogs(cx);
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
                        this.system.clone(),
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
        let language = cx.observe_global_in::<crate::platform::language::LanguageSettings>(
            window,
            |this, _, cx| {
                this.services.engine.update(cx, |store, cx| {
                    for tab in &mut store.engine.tabs {
                        tab.refresh_stage_data();
                    }
                    cx.notify();
                });
                cx.notify();
            },
        );
        let appearance = cx.observe_window_appearance(window, |_, w, cx| {
            let active = crate::design::current();
            if active.scheme == crate::design::Scheme::System {
                active.apply_for(w.appearance(), cx);
            }
        });
        engine.update(cx, |store, cx| {
            store.start_background_tasks(cx);
            if !paths.is_empty() {
                store.dispatch(AppCommand::OpenPaths(paths), Some(window), cx);
            }
        });
        Self {
            services,
            system: cx.new(|cx| SystemStatus::new(engine, cx)),
            live_bar,
            focus: cx.focus_handle(),
            layout: cx.new(LayoutPreferences::new),
            workspace: None,
            _subscriptions: [observe, language, appearance],
        }
    }
}

fn dispatch(engine: &Entity<EngineStore>, cmd: AppCommand, window: &mut Window, cx: &mut App) {
    engine.update(cx, |store, cx| store.dispatch(cmd, Some(window), cx));
}

fn action(
    engine: &Entity<EngineStore>,
    id: impl Into<gpui::ElementId>,
    name: impl Into<gpui::SharedString>,
    cmd: AppCommand,
) -> Button {
    let store = engine.clone();
    crate::components::action(id)
        .outline()
        .label(name)
        .on_click(move |_, w, cx| dispatch(&store, cmd.clone(), w, cx))
}

fn stage(phase: IndexPhase) -> String {
    match phase {
        IndexPhase::Opening => t!("open_progress").into_owned(),
        IndexPhase::Reading { offset, bytes } => {
            t!("open_reading", offset = offset, total = bytes).into_owned()
        }
        IndexPhase::Resources { bytes, packets } => {
            t!("open_manifest", bytes = bytes, boxes = packets).into_owned()
        }
        IndexPhase::Packets { processed, count } => {
            t!("open_packets", done = processed, total = count).into_owned()
        }
        IndexPhase::Linking { processed, count } => {
            t!("open_indexing", done = processed, total = count).into_owned()
        }
        IndexPhase::Diagnostics => t!("open_inspecting").into_owned(),
        IndexPhase::Preparing => t!("open_preparing").into_owned(),
    }
}

/// Only show a fraction inside a phase with a known total. Linking
/// records after reading the final byte is still work in progress.
fn phase_fraction(phase: IndexPhase) -> Option<f32> {
    let (done, total) = match phase {
        IndexPhase::Reading { offset, bytes } => (offset as f64, bytes as f64),
        IndexPhase::Packets { processed, count } | IndexPhase::Linking { processed, count } => {
            (processed as f64, count as f64)
        }
        _ => return None,
    };
    (total > 0.).then(|| (done / total).clamp(0., 1.) as f32)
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
            || t!("open_demo").into(),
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
    let fraction = phase_fraction(p.phase);
    Some(
        div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_x_3()
            .gap_y_1()
            .text_size(crate::design::metrics().small)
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
            .when_some(fraction, |el, ratio| {
                el.child(
                    div()
                        .w(px(74.))
                        .h(px(5.))
                        .rounded_sm()
                        .bg(colors::border())
                        .overflow_hidden()
                        .child(div().h_full().w(gpui::relative(ratio)).bg(colors::accent())),
                )
            })
            .when_some(partial, |el, tab| {
                let count = tab.session.frames.len();
                let bytes = crate::components::bytes(tab.session.source.len());
                let label = match count.checked_sub(1) {
                    Some(last) => t!("open_ready", last = last, position = bytes).into_owned(),
                    None => t!("open_waiting", bytes = bytes).into_owned(),
                };
                el.child(
                    readout(("open-coverage", task.0 as usize), label.clone())
                        .text_color(colors::accent())
                        .child(label),
                )
            })
            .child(div().flex_1())
            .child(
                action(
                    engine,
                    ("cancel-open", task.0 as usize),
                    t!("export_cancel"),
                    AppCommand::CancelOpen(task),
                )
                .xsmall(),
            ),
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
                .child(
                    div().text_color(colors::warning()).child(
                        t!(
                            "open_partial",
                            bytes = tab.session.source.len(),
                            total = info.total_bytes
                        )
                        .into_owned(),
                    ),
                )
                .when_some(tab.source_path.clone(), |el, path| {
                    el.child(
                        action(
                            engine,
                            "reopen-source",
                            t!("open_reopen"),
                            AppCommand::OpenPaths(vec![path]),
                        )
                        .xsmall(),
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
                t!(
                    "open_target_ready",
                    time = time,
                    track = target.track.0,
                    record = id.0
                )
                .into_owned(),
                true,
            ),
            TimeMatch::Gap => (
                t!("open_target_gap", time = time, track = target.track.0).into_owned(),
                true,
            ),
            TimeMatch::Indexing => (
                t!("open_target_waiting", time = time, track = target.track.0).into_owned(),
                false,
            ),
            _ => (
                t!("open_target_outside", time = time, track = target.track.0).into_owned(),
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
                            "jump-to-time",
                            t!("open_jump"),
                            AppCommand::Locate(Location::Time(target)),
                        )
                        .xsmall(),
                    )
                })
                .child(
                    action(
                        engine,
                        "clear-request",
                        t!("open_clear"),
                        AppCommand::DismissTimeRequest,
                    )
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
                .child(t!("open_some_failed"))
                .child(
                    action(
                        engine,
                        "retry-files",
                        t!("open_retry_files"),
                        AppCommand::OpenPaths(store.engine.retry_paths().to_vec()),
                    )
                    .xsmall(),
                )
                .child(
                    action(
                        engine,
                        "dismiss-status",
                        t!("open_close"),
                        AppCommand::ClearStatus,
                    )
                    .ghost()
                    .xsmall(),
                ),
        );
    }
    show.then_some(bar)
}

impl Render for AnalyzerWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.workspace {
            Some(workspace) => workspace.clone().into_any_element(),
            None => self.start_page(cx),
        };
        let system = self.system.clone();
        let root = div()
            .size_full()
            .on_action(cx.listener(|this, _: &crate::actions::Preferences, w, cx| {
                let view = this
                    .services
                    .engine
                    .read(cx)
                    .engine
                    .try_active_tab()
                    .map(|tab| tab.analysis_view)
                    .unwrap_or_default();
                super::workbench::open_preferences(
                    view,
                    this.layout.clone(),
                    this.workspace.as_ref().map(Entity::downgrade),
                    this.system.clone(),
                    w,
                    cx,
                );
            }))
            .on_action(move |_: &crate::actions::ShowSystemStatus, w, cx| {
                system.update(cx, |status, cx| status.details(w, cx))
            });
        #[cfg(feature = "diagnostics")]
        let root = root.on_action(|_: &crate::actions::ToggleProfiler, _, cx| {
            crate::diagnostics::Recorder::toggle(cx)
        });
        root.child(content)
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
        let hint = t!("open_drop");
        let buttons = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .items_center()
            .when(!paths.is_empty(), |row| {
                row.child(action(
                    engine,
                    "retry-open",
                    t!("open_retry"),
                    AppCommand::OpenPaths(paths.to_vec()),
                ))
            })
            .child(
                action(
                    engine,
                    "open-files",
                    t!("open_files"),
                    AppCommand::RequestOpenFileDialog,
                )
                .icon(IconName::FolderOpen)
                .tooltip(t!("open_files_hint"))
                .primary(),
            )
            .when(!live, |row| {
                row.child(
                    crate::components::action("start-live")
                        .outline()
                        .icon(IconName::Radio)
                        .label(t!("open_connect"))
                        .tooltip(t!("open_connect_hint"))
                        .on_click(cx.listener(|this, _, w, cx| this.toggle_live(w, cx))),
                )
            });

        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                readout("drop-source", hint.clone())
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
            t!("open_opening")
        } else if store.engine.live_start_pending() {
            t!("open_connecting")
        } else if failed {
            t!("open_source_failed")
        } else {
            t!("open_choose")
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
            .on_drop(move |files: &ExternalPaths, w, cx| {
                if !files.0.is_empty() {
                    dispatch(&drop_target, AppCommand::OpenPaths(files.0.to_vec()), w, cx);
                }
            })
            .bg(colors::deck())
            .text_color(colors::text_primary())
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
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
                            .max_w(px(if live { 780. } else { 588. }))
                            .min_h_0()
                            .overflow_y_scroll()
                            .drag_over::<ExternalPaths>(|style, _, _, _| {
                                style
                                    .border_color(colors::accent())
                                    .bg(colors::accent_dim())
                            })
                            .rounded(px(14.))
                            .p_6()
                            .shadow_sm()
                            .border_1()
                            .border_color(colors::border())
                            .bg(colors::bg_panel())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .justify_between()
                                    .gap_2()
                                    .child(crate::components::brand(true))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(super::language_picker(cx))
                                            .child(
                                                crate::components::icon_button(
                                                    "start-preferences",
                                                    IconName::Settings2,
                                                    t!("prefs_title"),
                                                )
                                                .on_click(|_, w, cx| {
                                                    w.dispatch_action(
                                                        Box::new(crate::actions::Preferences),
                                                        cx,
                                                    )
                                                }),
                                            ),
                                    ),
                            )
                            .child(
                                readout("source-heading", heading.clone())
                                    .text_size(crate::design::metrics().title)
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
                                let text = text.current().to_owned();
                                el.child(
                                    readout("source-message", text.clone())
                                        .text_sm()
                                        .text_color(if *error {
                                            colors::danger()
                                        } else {
                                            colors::text_secondary()
                                        })
                                        .child(text),
                                )
                            })
                            .when(live, |el| el.child(self.live_bar.clone()))
                            .when(!opening, |el| el.child(self.source_actions(live, cx))),
                    ),
            )
            .child(
                crate::components::workspace::status_strip()
                    .justify_end()
                    .child(self.system.clone()),
            )
            .into_any_element()
    }
}

fn example_row(engine: &Entity<EngineStore>) -> gpui::Div {
    let title = t!("open_http_demo");
    let description = t!("open_demo_hint");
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
        .child(
            action(
                engine,
                "open-example",
                t!("open_open_demo"),
                AppCommand::OpenExample,
            )
            .icon(IconName::BookOpen),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indexing_only_shows_progress_when_the_phase_has_a_total() {
        assert_eq!(phase_fraction(IndexPhase::Opening), None);
        assert_eq!(phase_fraction(IndexPhase::Diagnostics), None);
        assert_eq!(phase_fraction(IndexPhase::Preparing), None);
        assert_eq!(
            phase_fraction(IndexPhase::Reading {
                offset: 30,
                bytes: 120
            }),
            Some(0.25)
        );
        assert_eq!(
            phase_fraction(IndexPhase::Linking {
                processed: 0,
                count: 0
            }),
            None
        );
        assert_eq!(
            phase_fraction(IndexPhase::Packets {
                processed: 12,
                count: 12
            }),
            Some(1.)
        );
    }
}
