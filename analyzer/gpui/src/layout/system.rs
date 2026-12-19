//! One window-lifetime sampler and updater. Only this element and the open
//! details dialog observe new readings, never the media views or their stores.
use std::{path::PathBuf, sync::Arc, time::Duration};

use gpui::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, Render, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window,
    assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{Disableable as _, WindowExt as _};
use yams_diagnostics::{Diagnostic, log_failure};

#[cfg(feature = "diagnostics")]
use crate::diagnostics::{Recorder, SECONDS};

use crate::{
    components::{action, bytes, heading, primary, readout, tool},
    design::{self, colors, layout::Workspace, metrics},
    platform::{
        resources::{Sampler, Usage},
        update::{self, Update},
    },
    stores::EngineStore,
};

enum UpdateState {
    Idle,
    Checking,
    Current,
    Available(Update),
    Installing(Arc<update::Progress>),
    Installed { path: PathBuf, version: String },
    Failed(String),
}

impl UpdateState {
    fn failed(action: &'static str, error: update::UpdateError) -> Self {
        log_failure!(
            WARN,
            "analyzer.update",
            &error,
            error.diagnostic_or("update.failed"),
            "Analyzer update failed",
            action = action
        );
        Self::Failed(error.user_message())
    }
}

pub(super) struct SystemStatus {
    engine: Entity<EngineStore>,
    usage: Usage,
    update: UpdateState,
    _poll: Task<()>,
}

impl SystemStatus {
    pub fn new(engine: Entity<EngineStore>, cx: &mut Context<Self>) -> Self {
        let poll = cx.spawn(async move |this, cx| {
            let mut sampler = cx
                .background_executor()
                .spawn(async { Sampler::new() })
                .await;
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let usage;
                (sampler, usage) = cx
                    .background_executor()
                    .spawn(async move {
                        let usage = sampler.sample();
                        (sampler, usage)
                    })
                    .await;
                if this
                    .update(cx, |status, cx| {
                        status.usage = usage;
                        #[cfg(feature = "diagnostics")]
                        cx.global_mut::<Recorder>().poll();
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut status = Self {
            engine,
            usage: Usage::default(),
            update: UpdateState::Idle,
            _poll: poll,
        };
        if update::automatic() {
            status.run(None, cx);
        }
        status
    }

    fn run(&mut self, install: Option<Update>, cx: &mut Context<Self>) {
        if matches!(
            self.update,
            UpdateState::Checking | UpdateState::Installing(_) | UpdateState::Installed { .. }
        ) {
            return;
        }
        let progress = Arc::new(update::Progress::default());
        let (state, action) = if install.is_some() {
            (UpdateState::Installing(progress.clone()), "install")
        } else {
            (UpdateState::Checking, "check")
        };
        self.update = state;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let next = cx
                .background_executor()
                .spawn(async move {
                    if let Some(release) = install {
                        release
                            .install(&progress)
                            .map(|path| UpdateState::Installed {
                                path,
                                version: release.version.to_string(),
                            })
                    } else {
                        update::check()
                            .map(|found| found.map_or(UpdateState::Current, UpdateState::Available))
                    }
                })
                .await
                .unwrap_or_else(|error| UpdateState::failed(action, error));
            // The worker may finish after the owning window has closed.
            let _ = this.update(cx, |status, cx| {
                status.update = next;
                cx.notify();
            });
        })
        .detach();
    }

    fn activate_update(&mut self, cx: &mut Context<Self>) {
        match &self.update {
            UpdateState::Available(release) if release.installable => {
                self.run(Some(release.clone()), cx)
            }
            UpdateState::Available(release) => cx.open_url(&release.page()),
            UpdateState::Installed { path, .. } if self.engine.read(cx).can_restart() => {
                cx.set_restart_path(path.clone());
                cx.restart();
            }
            _ => self.run(None, cx),
        }
    }

    pub(super) fn details(&self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let owner = cx.entity();
        let details = cx.new(|cx: &mut Context<Details>| Details {
            #[cfg(not(feature = "diagnostics"))]
            _observe: cx.observe(&owner, |_, _, cx| cx.notify()),
            #[cfg(feature = "diagnostics")]
            _observe: cx.observe_in(&owner, window, |this, _, window, cx| {
                this.latency = window_latency(window);
                cx.notify();
            }),
            #[cfg(feature = "diagnostics")]
            latency: window_latency(window),
            owner,
        });
        window.open_dialog(cx, move |dialog, window, _| {
            dialog
                .title("关于 YAMS Analyzer")
                .w((window.viewport_size().width - px(32.))
                    .min(px(458.) * design::current().text_size.factor()))
                .child(details.clone())
        });
    }

    fn expanded(window: &Window) -> bool {
        !Workspace::current(window.viewport_size().width).narrow
    }

    pub fn remaining_width(window: &Window) -> Pixels {
        let width = window.viewport_size().width / design::current().text_size.factor();
        width - px(if Self::expanded(window) { 360. } else { 40. })
    }

    fn readings(&self) -> [String; 3] {
        let cpu = self
            .usage
            .cpu_percent
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(unavailable);
        let gpu = self
            .usage
            .gpu_percent
            .map(|pct| format!("≈{pct:.1}%"))
            .unwrap_or_else(|| memory(self.usage.gpu_bytes));
        [cpu, gpu, memory(self.usage.resident)]
    }
}

fn unavailable() -> String {
    "—".into()
}

fn memory(value: Option<u64>) -> String {
    value.map(|v| bytes(v as usize)).unwrap_or_else(unavailable)
}

impl Render for SystemStatus {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let [cpu, gpu, ram] = self.readings();
        let badge = match self.update {
            UpdateState::Available(_) => Some("有更新"),
            UpdateState::Installing(_) => Some("安装中"),
            UpdateState::Installed { .. } => Some("已更新"),
            _ => None,
        };
        let icon = if badge.is_some() {
            IconName::Download
        } else {
            IconName::Activity
        };
        #[cfg(feature = "diagnostics")]
        let recording = cx
            .global::<Recorder>()
            .remaining()
            .map(|seconds| match seconds {
                0 => "保存中".to_owned(),
                n => format!("录制 {n}s"),
            });
        #[cfg(feature = "diagnostics")]
        let icon = recording.as_ref().map_or(icon, |_| IconName::Activity);
        #[cfg(feature = "diagnostics")]
        let badge = recording.as_deref().or(badge);
        let label = format!(
            "进程资源与软件更新 · CPU {cpu} · GPU {gpu} · 内存 {ram} · {}",
            badge.unwrap_or(update::VERSION)
        );
        let expanded = Self::expanded(window);
        tool("system-status")
            .flex_none()
            .accessibility_label(label.clone())
            .tooltip(label)
            .px(px(4.))
            .icon(icon)
            .when(badge.is_some(), |button| {
                button.text_color(colors::accent())
            })
            .when(expanded, |button| {
                button.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .text_size(metrics().small)
                        .text_color(colors::text_secondary())
                        .child(format!("CPU {cpu}"))
                        .child(format!("GPU {gpu}"))
                        .child(format!("内存 {ram}"))
                        .child(
                            div().text_color(colors::accent()).child(
                                badge
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| format!("v{}", update::VERSION)),
                            ),
                        ),
                )
            })
            .on_click(cx.listener(|status, _, window, cx| status.details(window, cx)))
    }
}

struct Details {
    owner: Entity<SystemStatus>,
    _observe: Subscription,
    #[cfg(feature = "diagnostics")]
    latency: String,
}

impl Render for Details {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self.owner.read(cx);
        let [cpu, _, ram] = status.readings();
        let threads = status
            .usage
            .threads
            .map(|n| n.to_string())
            .unwrap_or_else(unavailable);
        let rows = [
            ("CPU", cpu),
            (
                "GPU 占用（估算）",
                status
                    .usage
                    .gpu_percent
                    .map(|pct| format!("{pct:.1}%"))
                    .unwrap_or_else(unavailable),
            ),
            ("GPU 资源分配", memory(status.usage.gpu_bytes)),
            ("常驻内存（RSS）", ram),
            ("峰值常驻内存", memory(status.usage.peak)),
            ("线程数", threads),
        ];
        let (message, button) = match &status.update {
            UpdateState::Idle => (
                "手动检查正式版本。此构建通过发布页下载更新。".to_string(),
                "检查更新",
            ),
            UpdateState::Checking => ("正在检查新版本…".into(), "检查中…"),
            UpdateState::Current => ("未发现更新的正式版本。".into(), "重新检查"),
            UpdateState::Available(release) if release.installable => (
                format!(
                    "发现 v{}。将下载并验证签名，安装后下次启动生效。",
                    release.version
                ),
                "下载并安装",
            ),
            UpdateState::Available(release) => (
                format!(
                    "发现 v{}。当前构建无法就地更新，请从发布页下载。",
                    release.version
                ),
                "前往下载",
            ),
            UpdateState::Installing(progress) => {
                let (received, total) = progress.bytes();
                let message = if received == 0 {
                    "正在验证更新签名…".into()
                } else if total == 0 {
                    format!("已下载 {}，可以继续分析。", memory(Some(received)))
                } else if received < total {
                    format!(
                        "下载中  ·  {} / {}",
                        memory(Some(received)),
                        memory(Some(total))
                    )
                } else {
                    "正在校验并安装，当前分析不会中断。".into()
                };
                (message, "安装中…")
            }
            UpdateState::Installed { version, .. } => (
                format!(
                    "v{version} 已安装，下次启动生效。关闭所有来源并等待导出结束后可立即重启。"
                ),
                "重启应用",
            ),
            UpdateState::Failed(error) => (error.clone(), "重新检查"),
        };
        let disabled = match status.update {
            UpdateState::Checking | UpdateState::Installing(_) => true,
            UpdateState::Installed { .. } => !status.engine.read(cx).can_restart(),
            _ => false,
        };
        let (link, page) = match &status.update {
            UpdateState::Available(release) if release.installable => ("版本说明", release.page()),
            _ => ("发布记录", update::RELEASES.to_owned()),
        };
        let owner = self.owner.clone();
        let actions = div()
            .flex()
            .flex_none()
            .flex_wrap()
            .gap_2()
            .child(
                primary("check-update")
                    .label(button)
                    .disabled(disabled)
                    .on_click(move |_, _, cx| owner.update(cx, SystemStatus::activate_update)),
            )
            .child(
                action("release-page")
                    .label(link)
                    .icon(IconName::ArrowUpRight)
                    .on_click(move |_, _, cx| cx.open_url(&page)),
            );
        // Reserve the dialog title and margins. A fixed fraction hides the
        // last row even when a short window has room for the entire panel.
        let body_height =
            window.viewport_size().height - px(128.) * design::current().text_size.factor();
        let body = div()
            .id("system-details")
            .max_h(body_height.max(px(0.)))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .text_size(metrics().font)
            .text_color(colors::text_secondary())
            .child(heading(format!("软件更新  ·  v{}", update::VERSION)))
            .child(
                readout("update-state", message.clone())
                    .flex_none()
                    .when(matches!(status.update, UpdateState::Failed(_)), |d| {
                        d.text_color(colors::danger())
                    })
                    .child(message),
            )
            .child(actions);
        #[cfg(feature = "diagnostics")]
        let body = body.child(profile_controls(window, &self.latency, cx));
        body
            .child(div().flex_none().w_full().h(px(1.)).bg(colors::border()))
            .child(heading("当前进程  ·  每秒采样"))
            .child(div().flex_none().flex().flex_col().children(rows.into_iter().map(|(name, value)| {
                readout(name, format!("{name} {value}")).flex().items_center().justify_between()
                    .min_h(metrics().row).child(name)
                    .child(div().text_color(colors::text_primary()).child(value))
            })))
            .child(div().flex_none().text_size(metrics().small).text_color(colors::text_muted())
                .child("CPU 以单核为 100%。GPU 占用按本进程的执行时间估算，资源分配量可能与常驻内存重叠。系统未提供的读数显示为 —。"))
    }
}

#[cfg(feature = "diagnostics")]
fn window_latency(window: &Window) -> String {
    // GPUI snapshots clone histograms. Only read them while the panel is open,
    // on the existing status tick, never from a per-frame render callback.
    let draw = window.frame_duration_snapshot().draw_duration_histogram;
    let input = window.input_latency_snapshot().latency_histogram;
    let millis = |ns| format!("{:.1} ms", ns as f64 / 1_000_000.);
    let draw = if draw.is_empty() {
        unavailable()
    } else {
        millis(draw.value_at_quantile(0.95))
    };
    let input = if input.is_empty() {
        unavailable()
    } else {
        millis(input.value_at_quantile(0.95))
    };
    format!("本窗口累计 P95  ·  绘制 {draw}  ·  输入至提交 {input}")
}

#[cfg(feature = "diagnostics")]
fn profile_controls(
    window: &Window,
    latency: &str,
    cx: &Context<Details>,
) -> impl IntoElement + use<> {
    use gpui::DebugFrameOverlayMode;

    let recorder = cx.global::<Recorder>();
    let remaining = recorder.remaining();
    let (message, label, failed) = match remaining {
        Some(0) => ("正在保存 Firefox Profiler 文件…".into(), "保存中", false),
        Some(n) => (format!("正在录制，{n} 秒后自动导出。"), "停止并导出", false),
        None => {
            let (text, failed) = match &recorder.last {
                Some(Ok(report)) => (
                    format!(
                        "已保存 {} 个标记，丢失 {} 个。用 Firefox Profiler 打开 JSON。",
                        report.count, report.lost
                    ),
                    report.lost > 0,
                ),
                Some(Err(error)) => (
                    format!(
                        "{} · {}",
                        analyzer_app::messages::TEXT.profile_failed,
                        error.user_message()
                    ),
                    true,
                ),
                None => (
                    format!("录制 GPUI 帧、列表和解码任务，{SECONDS} 秒后自动保存到本机。"),
                    false,
                ),
            };
            (text, "开始录制", failed)
        }
    };
    let overlay = match window.debug_frame_overlay_mode() {
        DebugFrameOverlayMode::Hidden => "帧耗时 · 关",
        DebugFrameOverlayMode::Minimal => "帧耗时 · 简洁",
        DebugFrameOverlayMode::Full => "帧耗时 · 详细",
    };
    let saved = recorder.last.as_ref().and_then(|r| r.as_ref().ok());
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap_2()
        .border_t_1()
        .border_color(colors::border())
        .pt_3()
        .child(heading("性能诊断"))
        .child(readout("profile-latency", latency.to_owned()).child(latency.to_owned()))
        .child(
            readout("profile-state", message.clone())
                .when(failed, |el| el.text_color(colors::warning()))
                .child(message),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .child(
                    primary("toggle-profile")
                        .label(label)
                        .disabled(remaining == Some(0))
                        .on_click(|_, w, cx| {
                            let starting = cx.global::<Recorder>().remaining().is_none();
                            Recorder::toggle(cx);
                            if starting && cx.global::<Recorder>().remaining().is_some() {
                                w.close_dialog(cx);
                            }
                        }),
                )
                .child(
                    action("frame-overlay")
                        .label(overlay)
                        .tooltip("切换 GPUI 帧耗时浮层")
                        .on_click(|_, w, _| w.cycle_debug_frame_overlay_mode()),
                )
                .when_some(saved.filter(|_| remaining.is_none()), |el, report| {
                    let path = report.path.clone();
                    el.child(
                        action("show-profile")
                            .label("显示文件")
                            .on_click(move |_, _, cx| cx.reveal_path(&path)),
                    )
                }),
        )
}

#[test]
fn update_owner_reports_once_per_failure_and_only_displays_reviewed_fields() {
    use std::io;

    use analyzer_app::messages::TEXT;
    use yams_diagnostics::{ResultExt, SourceLocation, testing::LogBuffer};

    let logs = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let error = Err::<(), _>(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "PRIVATE_PATH https://example.invalid/?sig=PRIVATE_TOKEN",
    ))
    .diagnose(update::UpdateError::File)
    .unwrap_err();
    assert!(!format!("{error} {error:?}").contains("PRIVATE"));
    assert!(logs.contents().is_empty());
    let UpdateState::Failed(message) = UpdateState::failed("install", error) else {
        panic!("an update failure should remain retryable");
    };
    assert_eq!(message, TEXT.update_file);
    let observed = logs.contents();
    assert_eq!(observed.lines().count(), 1);
    for token in [
        "analyzer.update",
        "install",
        "io.permission_denied",
        "UpdateError::File",
    ] {
        assert!(observed.contains(token), "{observed}");
    }
    assert!(!observed.contains("PRIVATE") && !observed.contains("example.invalid"));

    let error = update::UpdateError::Request {
        status: reqwest::StatusCode::FORBIDDEN,
        resource: "releases",
        origin: SourceLocation::caller(),
    };
    let UpdateState::Failed(message) = UpdateState::failed("check", error) else {
        panic!("expected a failed release check");
    };
    assert!(message.contains("HTTP 403") && !message.contains('{'));
    let observed = logs.contents();
    assert_eq!(observed.lines().count(), 2);
    let observed = observed.lines().nth(1).unwrap();
    for field in [
        "update.http_status",
        "status=403",
        "resource=releases",
        "system.rs:",
    ] {
        assert!(observed.contains(field), "{observed}");
    }
}
