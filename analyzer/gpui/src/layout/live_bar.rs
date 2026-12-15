use analyzer_app::{AppCommand, LiveState, SessionId, TransportView};
use analyzer_core::SessionOrigin;
use analyzer_live::{CaptureUsage, LiveProtocol, LiveStatus, redact_url};
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, Hsla, InteractiveElement as _,
    IntoElement, ParentElement, Render, StatefulInteractiveElement as _, Styled, Subscription,
    Window, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
    tooltip::Tooltip,
};

use crate::{components::StatusBadge, design::colors, stores::AppServices};

// As the user types, a partial username can parse as the hostname until the
// "@" arrives. Only show the protocol while editing, even for a valid URL.
fn stream_protocol(raw: &str) -> Option<LiveProtocol> {
    let trimmed = raw.trim();
    if redact_url(trimmed) == "[invalid stream URL]" {
        return None;
    }
    let (protocol, _) = LiveProtocol::from_url(trimmed).ok()?;
    Some(protocol)
}

fn protocol_label(protocol: LiveProtocol) -> &'static str {
    match protocol {
        LiveProtocol::HttpFlv => "HTTP-FLV",
        LiveProtocol::HttpFmp4 => "HTTP-fMP4",
        LiveProtocol::Hls => "HLS",
        LiveProtocol::Dash => "DASH",
        LiveProtocol::Rtmp => "RTMP",
        LiveProtocol::Rtsp => "RTSP",
        LiveProtocol::Moq => "MoQ",
    }
}

fn connect_command(raw: &str, strip_transport: bool) -> Option<AppCommand> {
    let protocol = stream_protocol(raw)?;
    Some(AppCommand::StartLiveCapture {
        url: raw.trim().to_owned(),
        strip_transport: strip_transport && protocol == LiveProtocol::HttpFlv,
    })
}

// The live handle is released after the final snapshot. The session still knows
// whether it kept HTTP records, even when they are currently hidden.
fn capture_transport_view(
    origin: SessionOrigin,
    has_records: bool,
    view: TransportView,
) -> Option<TransportView> {
    (origin == SessionOrigin::ReconstructedFlv
        && (has_records || view == TransportView::NotCaptured))
        .then_some(view)
}

fn capacity(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.)
    } else {
        format!("{bytes} B")
    }
}

fn counts(frames: usize, packets: usize, bytes: usize) -> String {
    format!("{frames} frames · {packets} packets · {}", capacity(bytes))
}

fn budget(usage: CaptureUsage) -> (u32, String) {
    // Show whichever ceiling will be hit first, including metadata on
    // low-bitrate streams. Only an actual terminal event means stopped.
    let percent = |n: usize, total: usize| {
        if total == 0 {
            100
        } else {
            ((n as u128 * 100) / total as u128).min(100) as u32
        }
    };
    let limits = usage.limits;
    let used =
        percent(usage.bytes, limits.max_bytes).max(percent(usage.records, limits.max_records));
    (
        used,
        format!(
            "{} of {} · {} of {} records including metadata. Capture stops at either limit. The indexed prefix remains available.",
            capacity(usage.bytes),
            capacity(limits.max_bytes),
            usage.records,
            limits.max_records
        ),
    )
}

// Never put free-form protocol errors (which may quote a signed URL or server
// response) in a label or tooltip.
fn failure_reason(error: &str) -> String {
    for prefix in [
        "HTTP-FLV request returned HTTP ",
        "HTTP-fMP4 request returned HTTP ",
        "HLS request returned HTTP ",
        "DASH request returned HTTP ",
        "CMAF request returned HTTP ",
    ] {
        if let Some(code) = error
            .strip_prefix(prefix)
            .and_then(|s| s.split_whitespace().next()?.parse::<u16>().ok())
            .filter(|code| (100..600).contains(code))
        {
            return format!("HTTP {code} from stream server");
        }
    }
    let lower = error.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        "Stream timed out"
    } else if lower.contains("refused") {
        "Connection refused"
    } else if lower.contains("unauthorized") || lower.contains("authentication") {
        "Authentication failed"
    } else if lower.contains("certificate") {
        "Certificate verification failed"
    } else if lower.contains("dns") || lower.contains("lookup") {
        "Host lookup failed"
    } else {
        "Stream failed · Check the URL and server"
    }
    .to_owned()
}

fn capture_feedback(
    status: &LiveStatus,
    live: &LiveState,
    attached: bool,
    snapshot: (usize, usize, usize),
) -> (&'static str, Hsla, String) {
    // The adapter retains the handle until it has delivered the last snapshot.
    if (!status.is_terminal() && !live.is_live) || (status.is_terminal() && attached) {
        return (
            "FINALIZING",
            colors::warning(),
            "Waiting for the final snapshot…".into(),
        );
    }
    let (frames, packets, bytes) = snapshot;
    let retained = || counts(frames, packets, bytes);
    match status {
        LiveStatus::Connecting => (
            "CONNECTING",
            colors::warning(),
            "Waiting for the stream…".into(),
        ),
        LiveStatus::Streaming {
            frames, packets, ..
        }
        | LiveStatus::Paused {
            frames, packets, ..
        } => {
            let mode = match (live.paused, live.following) {
                (_, false) => "Pinned",
                (true, true) => "Follow on resume",
                (false, true) => "Following",
            };
            let received = format!("{frames} frames · {packets} packets");
            if live.paused {
                (
                    "VIEW FROZEN",
                    colors::warning(),
                    format!(
                        "Still capturing · {mode} · {received} received · {} frames shown",
                        snapshot.0
                    ),
                )
            } else {
                ("LIVE", colors::audio(), format!("{mode} · {received}"))
            }
        }
        LiveStatus::Stopped { .. } => (
            "STOPPED",
            colors::text_secondary(),
            format!("Retained {}", retained()),
        ),
        LiveStatus::Failed(error) if error.starts_with("Capture limit reached") => (
            "LIMIT REACHED",
            colors::warning(),
            format!("Capture stopped · Retained {}", retained()),
        ),
        LiveStatus::Failed(error) => (
            "FAILED",
            colors::danger(),
            format!("{} · Retained {}", failure_reason(error), retained()),
        ),
    }
}

fn follow_commands(live: &LiveState) -> [Option<AppCommand>; 2] {
    [
        (live.paused && !live.following).then_some(AppCommand::ToggleLivePause),
        Some(AppCommand::SetLiveFollow(!live.following)),
    ]
}

#[derive(Clone, Copy)]
enum Control {
    Follow,
    Freeze,
    Keyframe,
    Stop,
}

pub struct LiveBar {
    services: AppServices,
    url_input: Entity<InputState>,
    strip_transport: bool,
    _subscriptions: Vec<Subscription>,
}

impl LiveBar {
    pub fn new(services: AppServices, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Paste an HTTP-FLV, HTTP-fMP4, HLS, DASH, RTMP, RTSP or MoQ URL")
                .masked(true)
        });

        let mut was_open = false;
        let mut was_pending = false;
        let sub_store = cx.observe_in(&services.engine, window, move |this, store, window, cx| {
            let engine = &store.read(cx).engine;
            let pending = engine.live_start_pending();
            let open = engine.live_bar_open;
            if (was_open && !open) || (was_pending && !pending) {
                this.strip_transport = false;
                this.url_input.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                    state.set_masked(true, window, cx);
                });
            }
            was_open = open;
            was_pending = pending;
            cx.notify();
        });
        let sub_input = cx.subscribe_in(&url_input, window, Self::on_input_event);

        Self {
            services,
            url_input,
            strip_transport: false,
            _subscriptions: vec![sub_store, sub_input],
        }
    }

    pub fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.url_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.url_input.read(cx).focus_handle(cx).is_focused(window)
    }

    fn connect_current_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.services.engine.read(cx).engine.live_start_pending() {
            return;
        }
        let Some(command) = connect_command(&self.url_input.read(cx).value(), self.strip_transport)
        else {
            return;
        };
        self.url_input
            .update(cx, |state, cx| state.set_masked(true, window, cx));
        self.services.dispatch(command, Some(window), cx);
    }

    fn on_input_event(
        &mut self,
        _state: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Focus => {
                self.services
                    .dispatch(AppCommand::SetEditingInput(true), Some(window), cx);
            }
            InputEvent::Blur => {
                self.url_input
                    .update(cx, |state, cx| state.set_masked(true, window, cx));
                self.services
                    .dispatch(AppCommand::SetEditingInput(false), Some(window), cx);
            }
            InputEvent::PressEnter { .. } => {
                self.connect_current_url(window, cx);
            }
            InputEvent::Change => {
                if self.strip_transport
                    && stream_protocol(&self.url_input.read(cx).value())
                        != Some(LiveProtocol::HttpFlv)
                {
                    self.strip_transport = false;
                }
                cx.notify();
            }
        }
    }

    fn control(&self, id: SessionId, action: Control, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        if tab.id != id
            || !tab.live.is_live
            || store.active_live_status().is_none_or(|s| s.is_terminal())
        {
            return;
        }
        match action {
            Control::Follow => {
                for command in follow_commands(&tab.live).into_iter().flatten() {
                    self.services.dispatch(command, Some(window), cx);
                }
            }
            Control::Freeze => {
                self.services
                    .dispatch(AppCommand::ToggleLivePause, Some(window), cx)
            }
            Control::Keyframe => self
                .services
                .engine
                .update(cx, |store, cx| store.request_live_idr(cx)),
            Control::Stop => self
                .services
                .dispatch(AppCommand::StopLiveCapture, Some(window), cx),
        }
    }

    fn editor(&self, pending: bool, cx: &Context<Self>) -> impl IntoElement {
        let url = self.url_input.read(cx).value();
        let protocol = stream_protocol(&url);
        let enabled = protocol.is_some() && !pending;
        let invalid = !url.trim().is_empty() && protocol.is_none();
        Self::row()
            .child(
                div()
                    .flex_none()
                    .text_color(colors::config())
                    .child("Stream URL"),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.url_input)
                        .xsmall()
                        .mask_toggle()
                        .readonly(pending),
                ),
            )
            .when(invalid, |el| {
                el.child(
                    div()
                        .text_color(colors::warning())
                        .child("Check scheme and host"),
                )
            })
            .when_some(protocol, |el, protocol| {
                el.child(StatusBadge::new(protocol_label(protocol)).config())
            })
            .when(protocol == Some(LiveProtocol::HttpFlv), |el| {
                el.child(
                    Checkbox::new("live-strip-transport")
                        .xsmall()
                        .flex_none()
                        .label("Strip transport")
                        .checked(self.strip_transport)
                        .disabled(pending)
                        .tooltip("Keep only FLV media. HTTP headers, chunks and trailers cannot be recovered after capture.")
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.strip_transport = *checked;
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new("live-connect-btn")
                    .label(if pending { "Starting…" } else { "Connect" })
                    .tooltip("Open the stream in a new tab (Enter)")
                    .disabled(!enabled)
                    .xsmall()
                    .primary()
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.connect_current_url(window, cx);
                    })),
            )
            .child(
                Button::new("live-cancel-btn")
                    .label(if pending { "Hide" } else { "Cancel" })
                    .tooltip(if pending {
                        "Hide this input while the stream starts"
                    } else {
                        "Discard the URL and close (Esc)"
                    })
                    .xsmall()
                    .ghost()
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.services
                            .dispatch(AppCommand::ToggleLiveBar, Some(window), cx);
                    })),
            )
    }

    fn row() -> gpui::Div {
        div()
            .h(px(34.))
            .flex_none()
            .w_full()
            .px_3()
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
    }

    fn capture_row(
        &self,
        status: LiveStatus,
        width: gpui::Pixels,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let id = tab.id;
        let live = &tab.live;
        let protocol = store.active_live_protocol();
        let summary = &tab.session.summary;
        let (badge, color, detail) = capture_feedback(
            &status,
            live,
            protocol.is_some(),
            (
                summary.frame_count,
                summary.packet_count,
                summary.total_bytes,
            ),
        );
        let running = live.is_live && !status.is_terminal();
        let connected = running && !matches!(status, LiveStatus::Connecting);
        let keyframe = matches!(protocol, Some(LiveProtocol::Rtsp | LiveProtocol::Moq));
        let transport = capture_transport_view(
            tab.session.origin,
            !tab.session.transport.is_empty(),
            tab.transport_view,
        );
        let usage = store.active_capture_usage().map(budget);
        let position = tab.inspected_frame().map(|id| format!("Viewing #{}", id.0));
        let compact = width < px(980.);
        let detail = match (&position, live.following) {
            (Some(position), false) if running => format!("{position} · {detail}"),
            _ => detail,
        };
        Self::row()
            .child(StatusBadge::new(badge).live(color))
            .child(div().id("capture-status").flex_1().min_w_0().truncate()
                .text_color(colors::text_secondary()).child(detail.clone())
                .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx)))
            .when_some(usage.filter(|(used,_)| !compact || *used>=80),|el,(used,full)| {
                let label = if used==0 {"Capacity <1%".to_owned()} else {format!("Capacity {used}%")};
                el.child(div().id("live-budget").flex_none().text_xs()
                    .text_color(if used>=80 {colors::warning()} else {colors::text_secondary()})
                    .child(label).tooltip(move |w,cx| Tooltip::new(full.clone()).build(w,cx)))
            })
            .when_some(transport, |el, view| {
                if view == TransportView::NotCaptured {
                    return el.child(
                        div().id("live-media-only").flex_none()
                            .child(StatusBadge::new("Media only").live(colors::config()))
                            .tooltip(|window, cx| {
                                Tooltip::new("HTTP records were not captured. Reconnect with Strip transport off to inspect them.")
                                    .build(window, cx)
                            }),
                    );
                }
                el.child(
                    Checkbox::new(("live-strip-view", id.0 as usize))
                        .xsmall()
                        .flex_none()
                        .label("Strip transport")
                        .checked(view == TransportView::MediaOnly)
                        .tooltip("Hide HTTP records in this tab. Capture is unchanged. Uncheck to show them again.")
                        .on_click(cx.listener(move |this, checked: &bool, window, cx| {
                            if this.services.engine.read(cx).active_tab().id == id {
                                this.services.dispatch(AppCommand::SetStripTransport(*checked), Some(window), cx);
                            }
                        })),
                )
            })
            .when(connected, |el| {
                el.child(
                    Button::new("live-follow-btn")
                        .label(if live.following { "Pin selection" } else { "Go live" })
                        .tooltip(if live.following {
                            "Keep the current selection as new frames arrive"
                        } else {
                            "Resume updates and follow the latest visible frame"
                        })
                        .xsmall()
                        .when(live.following, |btn| btn.outline())
                        .when(!live.following, |btn| btn.primary())
                        .on_click(cx.listener(move |this, _, window, cx| this.control(id, Control::Follow, window, cx))),
                )
                .child(
                    Button::new("live-pause-btn")
                        .icon(if live.paused { IconName::Play } else { IconName::Pause })
                        .label(match (live.paused, live.following) {
                            (false, _) => "Freeze view",
                            (true, true) => "Resume live",
                            (true, false) => "Resume view",
                        })
                        .tooltip(match (live.paused, live.following) {
                            (false, _) => "Freeze the displayed snapshot. Capture continues in the background.",
                            (true, true) => "Resume updates and follow the latest visible frame",
                            (true, false) => "Resume updates while keeping the current selection pinned",
                        })
                        .xsmall()
                        .outline()
                        .on_click(cx.listener(move |this, _, window, cx| this.control(id, Control::Freeze, window, cx))),
                )
                .when(keyframe, |el| el.child(
                    Button::new("live-idr-btn")
                        .label("Keyframe")
                        .tooltip("Ask the stream server for a new keyframe")
                        .xsmall()
                        .ghost()
                        .on_click(cx.listener(move |this, _, window, cx| this.control(id, Control::Keyframe, window, cx))),
                ))
            })
            .when(running, |el| el.child(
                Button::new("live-stop-btn")
                    .icon(IconName::Square)
                    .label("Stop")
                    .tooltip("Stop capture and keep the final snapshot for inspection")
                    .xsmall()
                    .danger()
                    .on_click(cx.listener(move |this, _, window, cx| this.control(id, Control::Stop, window, cx))),
            ))
    }
}

impl Render for LiveBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .when(store.engine.live_bar_open, |el| {
                el.child(self.editor(store.engine.live_start_pending(), cx))
            })
            .when_some(store.active_live_status(), |el, status| {
                el.child(self.capture_row(status, window.viewport_size().width, cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_capture_is_opt_in_and_only_applies_to_http_flv() {
        for scheme in [
            "http", "https", "rtmp", "rtmps", "rtsp", "rtsps", "moq", "moqt",
        ] {
            let url = format!("{scheme}://example.org/live?name=test");
            for checked in [false, true] {
                assert_eq!(
                    connect_command(&format!("  {url}  "), checked),
                    Some(AppCommand::StartLiveCapture {
                        url: url.clone(),
                        strip_transport: checked && matches!(scheme, "http" | "https"),
                    })
                );
            }
        }
        assert_eq!(connect_command("invalid", true), None);

        for (url, expected) in [
            (
                "http://example.org/fmp4/v1/live/cam.mp4",
                LiveProtocol::HttpFmp4,
            ),
            (
                "https://example.org/live/cam.fmp4?token=secret",
                LiveProtocol::HttpFmp4,
            ),
            (
                "http://example.org/hls/v1/live/cam/master.m3u8?token=secret",
                LiveProtocol::Hls,
            ),
            (
                "http://example.org/dash/v1/live/cam/manifest.mpd?token=secret",
                LiveProtocol::Dash,
            ),
            ("https://example.org:4443/moq/live/cam", LiveProtocol::Moq),
        ] {
            assert_eq!(stream_protocol(url), Some(expected));
            assert_eq!(
                connect_command(url, true),
                Some(AppCommand::StartLiveCapture {
                    url: url.to_owned(),
                    strip_transport: false,
                })
            );
        }
    }

    #[test]
    fn strip_view_distinguishes_hidden_records_from_an_omitted_capture() {
        use SessionOrigin::{LiveTransport, ReconstructedFlv, Recording};
        use TransportView::{Full, MediaOnly, NotCaptured};

        assert_eq!(capture_transport_view(ReconstructedFlv, false, Full), None);
        assert_eq!(
            capture_transport_view(ReconstructedFlv, false, NotCaptured),
            Some(NotCaptured)
        );
        for view in [Full, MediaOnly] {
            assert_eq!(
                capture_transport_view(ReconstructedFlv, true, view),
                Some(view)
            );
            assert_eq!(capture_transport_view(LiveTransport, true, view), None);
            assert_eq!(capture_transport_view(Recording, true, view), None);
        }
    }

    #[test]
    fn preview_and_failure_feedback_do_not_echo_stream_secrets() {
        let url = "rtsp://viewer:password@[::1]:8554/camera/private?token=secret#key";
        assert_eq!(stream_protocol(url), Some(LiveProtocol::Rtsp));
        assert_eq!(stream_protocol("rtsp://viewer"), Some(LiveProtocol::Rtsp));
        for invalid in ["", "not a URL", "ftp://example.org/private", "rtsp:///path"] {
            assert!(stream_protocol(invalid).is_none());
        }
        let error = failure_reason(&format!("Connection refused for {url}"));
        assert_eq!(error, "Connection refused");
        assert_eq!(
            failure_reason("HTTP-FLV request returned HTTP 403 Forbidden"),
            "HTTP 403 from stream server"
        );
        assert_eq!(
            failure_reason("HTTP-fMP4 request returned HTTP 404 Not Found"),
            "HTTP 404 from stream server"
        );
        assert_eq!(
            failure_reason("HLS request returned HTTP 401 Unauthorized"),
            "HTTP 401 from stream server"
        );
        assert_eq!(
            failure_reason("DASH request returned HTTP 503 Service Unavailable"),
            "HTTP 503 from stream server"
        );
    }

    #[test]
    fn go_live_unfreezes_the_view_while_pinning_keeps_it_frozen() {
        let mut live = LiveState::default();
        live.is_live = true;
        live.following = true;
        live.paused = true;
        assert_eq!(
            follow_commands(&live),
            [None, Some(AppCommand::SetLiveFollow(false))]
        );
        live.following = false;
        assert_eq!(
            follow_commands(&live),
            [
                Some(AppCommand::ToggleLivePause),
                Some(AppCommand::SetLiveFollow(true)),
            ]
        );
        live.paused = false;
        assert_eq!(
            follow_commands(&live),
            [None, Some(AppCommand::SetLiveFollow(true))]
        );
    }

    #[test]
    fn budget_shows_the_closer_limit_even_for_small_media_samples() {
        let mut usage = CaptureUsage {
            bytes: 10,
            records: 81,
            limits: analyzer_live::CaptureLimits {
                max_bytes: 1024,
                max_records: 100,
            },
        };
        assert_eq!(budget(usage).0, 81);
        usage.bytes = 1024;
        assert_eq!(budget(usage).0, 100);
        assert!(budget(usage).1.contains("81 of 100"));
    }

    #[test]
    fn frozen_counters_show_input_until_the_final_snapshot_is_delivered() {
        let mut live = LiveState::default();
        live.is_live = true;
        live.paused = true;
        let snapshot = (7, 16, 1024);
        let paused = LiveStatus::Paused {
            frames: 12,
            packets: 31,
            bytes: 4096,
        };
        let (badge, _, detail) = capture_feedback(&paused, &live, true, snapshot);
        assert_eq!(badge, "VIEW FROZEN");
        assert!(detail.contains("Still capturing") && detail.contains("12 frames"));
        let stopped = LiveStatus::Stopped {
            frames: 12,
            packets: 31,
            bytes: 4096,
        };
        live.is_live = false;
        assert_eq!(
            capture_feedback(&paused, &live, true, snapshot).0,
            "FINALIZING"
        );
        assert_eq!(
            capture_feedback(&stopped, &live, true, snapshot).0,
            "FINALIZING"
        );
        let (badge, _, detail) = capture_feedback(&stopped, &live, false, snapshot);
        assert_eq!(badge, "STOPPED");
        assert_eq!(detail, "Retained 7 frames · 16 packets · 1.0 KiB");
        let limit = LiveStatus::Failed("Capture limit reached (123 bytes)".to_owned());
        assert_eq!(
            capture_feedback(&limit, &live, false, snapshot).0,
            "LIMIT REACHED"
        );
    }
}
