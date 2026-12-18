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
        let viewport = cx.new(|_| ViewportStore::default());
        let services = AppServices {
            engine: engine.clone(),
            viewport: viewport.clone(),
            previews: cx
                .new(|cx| crate::stores::previews::Previews::new(engine.clone(), viewport, cx)),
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
    crate::components::action((name, index))
        .outline()
        .label(name)
        .on_click(move |_, w, cx| dispatch(&store, cmd.clone(), w, cx))
}

fn stage(phase: IndexPhase) -> String {
    match phase {
        IndexPhase::Opening => "正在打开来源…".to_owned(),
        IndexPhase::Reading { offset, bytes } => format!("读取 · {} / {} B", offset, bytes),
        IndexPhase::Resources { bytes, packets } => {
            format!("读取清单与分片 · {bytes} B · {packets} 个 Box")
        }
        IndexPhase::Packets { processed, count } => {
            format!("重组数据包 · {processed} / {count}")
        }
        IndexPhase::Linking { processed, count } => {
            format!("索引记录 · {processed} / {count}")
        }
        IndexPhase::Diagnostics => "正在检查码流…".to_owned(),
        IndexPhase::Preparing => "正在准备时间轴与记录…".to_owned(),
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
            || "内置示例".into(),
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
                    Some(last) => format!("已可查看 #0–#{last} · {bytes}"),
                    None => format!("已读取 {bytes}，等待完整记录"),
                };
                el.child(
                    readout(("open-coverage", task.0 as usize), label.clone())
                        .text_color(colors::accent())
                        .child(label),
                )
            })
            .child(div().flex_1())
            .child(action(engine, "取消", AppCommand::CancelOpen(task)).xsmall()),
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
                    "部分索引 · 当前可用 {} / {} B · 只能导出已索引的部分",
                    tab.session.source.len(),
                    info.total_bytes
                )))
                .when_some(tab.source_path.clone(), |el, path| {
                    el.child(
                        action(engine, "重新打开文件", AppCommand::OpenPaths(vec![path])).xsmall(),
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
                    "{time} 已可定位 · 轨道 {} · 最近的记录 #{}",
                    target.track.0, id.0
                ),
                true,
            ),
            TimeMatch::Gap => (
                format!("已索引到 {time} · 轨道 {} 此处有音频缺口", target.track.0),
                true,
            ),
            TimeMatch::Indexing => (
                format!(
                    "正在等待 {time} · 轨道 {} · 完成后保留当前位置",
                    target.track.0
                ),
                false,
            ),
            _ => (
                format!("{time} 不在轨道 {} 的已索引范围内", target.track.0),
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
                            "跳到目标时间",
                            AppCommand::Locate(Location::Time(target)),
                        )
                        .xsmall(),
                    )
                })
                .child(
                    action(engine, "清除目标", AppCommand::DismissTimeRequest)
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
                .child("部分文件未能打开")
                .child(
                    action(
                        engine,
                        "重试未打开的文件",
                        AppCommand::OpenPaths(store.engine.retry_paths().to_vec()),
                    )
                    .xsmall(),
                )
                .child(
                    action(engine, "关闭", AppCommand::ClearStatus)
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
        let root =
            div()
                .size_full()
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
        let hint = "拖入媒体、抓包文件或本地点播清单（.m3u8 / .mpd）。独立 fMP4 分片可与初始化文件一起打开。";
        let buttons = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .items_center()
            .when(!paths.is_empty(), |row| {
                row.child(action(
                    engine,
                    "重试",
                    AppCommand::OpenPaths(paths.to_vec()),
                ))
            })
            .child(
                action(engine, "打开文件…", AppCommand::RequestOpenFileDialog)
                    .icon(IconName::FolderOpen)
                    .tooltip("打开一份或多份媒体、抓包文件 · ⌘O")
                    .primary(),
            )
            .when(!live, |row| {
                row.child(
                    crate::components::action("start-live")
                        .outline()
                        .icon(IconName::Radio)
                        .label("连接直播…")
                        .tooltip("连接 HTTP-FLV、HTTP-fMP4、HLS、DASH、RTMP、RTSP 或 MoQ · ⌘L")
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
            "正在打开媒体"
        } else if store.engine.live_start_pending() {
            "正在连接直播…"
        } else if failed {
            "无法打开来源"
        } else {
            "选择分析来源"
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
                            .child(crate::components::brand(true))
                            .child(
                                readout("source-heading", heading)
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
    let title = "HTTP-FLV 示例";
    let description = "从一次时间戳回退和一处 NAL 截断开始。打开书本图标，查看当前选择的解释。";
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
        .child(action(engine, "打开示例", AppCommand::OpenExample).icon(IconName::BookOpen))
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
