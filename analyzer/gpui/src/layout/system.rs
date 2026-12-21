//! One window-lifetime sampler and updater. Only this element and the open
//! details dialog observe new readings, never the media views or their stores.
use std::{path::PathBuf, sync::Arc, time::Duration};

use gpui::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, Render, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window,
    assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{Disableable as _, WindowExt as _};
use rust_i18n::t;
use yams_diagnostics::{Diagnostic, log_failure};

#[cfg(feature = "diagnostics")]
use crate::diagnostics::{Recorder, SECONDS};

use crate::{
    components::{action, bytes, heading, primary, readout, tool},
    design::{self, colors, layout::Workspace, metrics},
    platform::{
        preferences::DesktopSettings,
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
    Failed(update::UpdateError),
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
        Self::Failed(error)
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
        if update::automatic() && cx.global::<DesktopSettings>().check_updates {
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
                .title(t!("system_about"))
                .w((window.viewport_size().width - px(32.))
                    .min(px(458.) * design::current().text_size.factor()))
                .child(details.clone())
        });
    }

    fn expanded(window: &Window, show_resources: bool) -> bool {
        show_resources && !Workspace::current(window.viewport_size().width).narrow
    }

    pub fn remaining_width(window: &Window, show_resources: bool) -> Pixels {
        let width = window.viewport_size().width / design::current().text_size.factor();
        width
            - px(if Self::expanded(window, show_resources) {
                412.
            } else {
                40.
            })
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
            UpdateState::Available(_) => Some(t!("system_available")),
            UpdateState::Installing(_) => Some(t!("system_installing")),
            UpdateState::Installed { .. } => Some(t!("system_installed")),
            _ => None,
        };
        let badge = badge.as_deref();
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
                0 => t!("system_saving").into_owned(),
                n => t!("system_recording", seconds = n).into_owned(),
            });
        #[cfg(feature = "diagnostics")]
        let icon = recording.as_ref().map_or(icon, |_| IconName::Activity);
        #[cfg(feature = "diagnostics")]
        let badge = recording.as_deref().or(badge);
        let label = t!(
            "system_summary",
            cpu = cpu,
            gpu = gpu,
            memory = ram,
            version = badge.unwrap_or(update::VERSION)
        )
        .into_owned();
        let expanded = Self::expanded(window, cx.global::<DesktopSettings>().show_resources);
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
                // Periodic samples must not move the selection or status actions.
                let reading = |width: f32, value: String| {
                    div().w(metrics().small * width).truncate().child(value)
                };
                button.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(metrics().small)
                        .text_color(colors::text_secondary())
                        .child(reading(6.8, format!("CPU {cpu}")))
                        .child(reading(8.8, format!("GPU {gpu}")))
                        .child(reading(
                            10.6,
                            t!("system_memory", memory = ram).into_owned(),
                        ))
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
            ("CPU".into(), cpu),
            (
                t!("system_gpu"),
                status
                    .usage
                    .gpu_percent
                    .map(|pct| format!("{pct:.1}%"))
                    .unwrap_or_else(unavailable),
            ),
            (t!("system_gpu_memory"), memory(status.usage.gpu_bytes)),
            (t!("system_rss"), ram),
            (t!("system_peak"), memory(status.usage.peak)),
            (t!("system_threads"), threads),
        ];
        let (message, button) = match &status.update {
            UpdateState::Idle => (
                if update::automatic() {
                    t!("prefs_check_off")
                } else {
                    t!("system_manual")
                }
                .into_owned(),
                t!("action_check_update"),
            ),
            UpdateState::Checking => (t!("system_checking").into(), t!("system_check_progress")),
            UpdateState::Current => (t!("system_latest").into(), t!("system_recheck")),
            UpdateState::Available(release) if release.installable => (
                t!("system_download_hint", version = release.version).into_owned(),
                t!("system_install"),
            ),
            UpdateState::Available(release) => (
                t!("system_manual_hint", version = release.version).into_owned(),
                t!("system_download"),
            ),
            UpdateState::Installing(progress) => {
                let (received, total) = progress.bytes();
                let message = if received == 0 {
                    t!("system_verify").into()
                } else if total == 0 {
                    t!("system_downloaded", size = memory(Some(received))).into_owned()
                } else if received < total {
                    t!(
                        "system_downloading",
                        received = memory(Some(received)),
                        total = memory(Some(total))
                    )
                    .into_owned()
                } else {
                    t!("system_install_hint").into()
                };
                (message, t!("system_install_progress"))
            }
            UpdateState::Installed { version, .. } => (
                t!("system_restart_hint", version = version).into_owned(),
                t!("system_restart"),
            ),
            UpdateState::Failed(error) => (error.user_message(), t!("system_recheck")),
        };
        let disabled = match status.update {
            UpdateState::Checking | UpdateState::Installing(_) => true,
            UpdateState::Installed { .. } => !status.engine.read(cx).can_restart(),
            _ => false,
        };
        let (link, page) = match &status.update {
            UpdateState::Available(release) if release.installable => {
                (t!("system_notes"), release.page())
            }
            _ => (t!("system_releases"), update::RELEASES.to_owned()),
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
            .child(heading(
                t!("system_updates", version = update::VERSION).into_owned(),
            ))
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
        body.child(div().flex_none().w_full().h(px(1.)).bg(colors::border()))
            .child(heading(t!("system_process")))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .children(rows.into_iter().enumerate().map(|(index, (name, value))| {
                        readout(("system-stat", index), format!("{name} {value}"))
                            .flex()
                            .items_center()
                            .justify_between()
                            .min_h(metrics().row)
                            .child(name)
                            .child(div().text_color(colors::text_primary()).child(value))
                    })),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(metrics().small)
                    .text_color(colors::text_muted())
                    .child(t!("system_resources")),
            )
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
    t!("system_latency", draw = draw, input = input).into_owned()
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
        Some(0) => (t!("system_profile_save").into(), t!("system_saving"), false),
        Some(n) => (
            t!("system_profile_record", seconds = n).into_owned(),
            t!("system_profile_stop"),
            false,
        ),
        None => {
            let (text, failed) = match &recorder.last {
                Some(Ok(report)) => (
                    t!(
                        "system_profile_done",
                        saved = report.count,
                        dropped = report.lost
                    )
                    .into_owned(),
                    report.lost > 0,
                ),
                Some(Err(error)) => (
                    format!("{} · {}", t!("profile_failed"), error.user_message()),
                    true,
                ),
                None => (
                    t!("system_profile_help", seconds = SECONDS).into_owned(),
                    false,
                ),
            };
            (text, t!("system_profile_start"), failed)
        }
    };
    let overlay = match window.debug_frame_overlay_mode() {
        DebugFrameOverlayMode::Hidden => t!("system_overlay_off"),
        DebugFrameOverlayMode::Minimal => t!("system_overlay_brief"),
        DebugFrameOverlayMode::Full => t!("system_overlay_detail"),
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
        .child(heading(t!("system_diagnostics")))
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
                        .tooltip(t!("system_overlay_hint"))
                        .on_click(|_, w, _| w.cycle_debug_frame_overlay_mode()),
                )
                .when_some(saved.filter(|_| remaining.is_none()), |el, report| {
                    let path = report.path.clone();
                    el.child(
                        action("show-profile")
                            .label(t!("system_reveal"))
                            .on_click(move |_, _, cx| cx.reveal_path(&path)),
                    )
                }),
        )
}

#[test]
fn update_owner_reports_once_per_failure_and_only_displays_reviewed_fields() {
    use std::io;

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
    assert_eq!(message.user_message(), t!("update_file"));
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
    let message = message.user_message();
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
