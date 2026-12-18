use analyzer_app::{AppCommand, LiveState, SessionId, TransportView};
use analyzer_live::{CaptureUsage, LiveProtocol, LiveStatus, redact_url};
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, Hsla, IntoElement, ParentElement,
    Render, StatefulInteractiveElement as _, Styled, Subscription, Window, assets::IconName, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::ButtonVariants as _,
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
    tooltip::Tooltip,
};

use crate::{
    components::{StatusBadge, action, primary, readout, tool},
    design::{colors, metrics},
    stores::AppServices,
};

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
        strip_transport: strip_transport && protocol.supports_strip(),
    })
}

// The live handle is released after the final snapshot. The session still knows
// whether it kept HTTP records, even when they are currently hidden.
fn capture_transport_view(
    supports_http: bool,
    has_records: bool,
    view: TransportView,
) -> Option<TransportView> {
    (supports_http && (has_records || view == TransportView::NotCaptured)).then_some(view)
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

fn counts(frames: usize, packets: usize) -> String {
    format!("{frames} 条记录 · {packets} 个包")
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
            "{} / {} · {} / {} 条记录（含元数据）。待处理数据、保留的协议字节和重组的媒体都占用采集额度。任一上限触发后停止采集，已收部分仍可查看。",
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
    match error {
        analyzer_live::errors::MISSING_INIT => {
            return "缺少 moov，请打开 HLS/DASH 清单或同时选择本地初始化段与媒体分片".into();
        }
        analyzer_live::errors::MISSING_FRAGMENT => {
            return "缺少 moof，请在本地打开普通 MP4 或使用 fMP4 流".into();
        }
        _ => {}
    }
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
            return format!("服务器返回 HTTP {code}");
        }
    }
    let lower = error.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        "接收超时"
    } else if lower.contains("refused") {
        "服务器拒绝连接"
    } else if lower.contains("unauthorized") || lower.contains("authentication") {
        "身份验证失败"
    } else if lower.contains("certificate") {
        "证书验证失败"
    } else if lower.contains("dns") || lower.contains("lookup") {
        "无法解析主机名"
    } else {
        "接收失败，请检查直播地址和服务器状态"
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
            "正在收尾",
            colors::warning(),
            "正在发布最后一份快照…".into(),
        );
    }
    // LiveStatus.bytes is the capture budget, which can count a chunk and
    // its reconstructed tags. Keep the visible byte count on the indexed
    // source before and after stop, including while publication is frozen.
    let (indexed_frames, indexed_packets, indexed_bytes) = snapshot;
    let size = capacity(indexed_bytes);
    let retained = || {
        format!(
            "{} · 已索引 {size}",
            counts(indexed_frames, indexed_packets)
        )
    };
    match status {
        LiveStatus::Connecting => ("正在连接", colors::warning(), "正在等待媒体数据…".into()),
        LiveStatus::Streaming {
            frames, packets, ..
        }
        | LiveStatus::Paused {
            frames, packets, ..
        } => {
            let received = counts(*frames, *packets);
            if live.paused {
                (
                    "已冻结",
                    colors::warning(),
                    format!("仍在接收 · {received}  /  快照 {indexed_frames} 条 · 已索引 {size}"),
                )
            } else if live.following {
                (
                    "实时跟随",
                    colors::audio(),
                    format!("已接收 {received} · 已索引 {size}"),
                )
            } else {
                (
                    "位置已固定",
                    colors::accent(),
                    format!("仍在接收 · {received} · 已索引 {size}"),
                )
            }
        }
        LiveStatus::Stopped { .. } => (
            "已停止",
            colors::text_secondary(),
            format!("保留 {}", retained()),
        ),
        LiveStatus::Failed(error) if error.starts_with("Capture limit reached") => (
            "已达上限",
            colors::warning(),
            format!("已停止采集 · 保留 {}", retained()),
        ),
        LiveStatus::Failed(error) => (
            "接收中断",
            colors::danger(),
            format!("{} · 保留 {}", failure_reason(error), retained()),
        ),
    }
}

/// Updating the snapshot and seeking to its edge are separate choices.
/// Never let the first publication after Restore move the inspected point.
fn follow_commands(live: &LiveState) -> [Option<AppCommand>; 2] {
    [
        live.paused.then_some(AppCommand::ToggleLivePause),
        Some(AppCommand::SetLiveFollow(live.paused || !live.following)),
    ]
}

fn freeze_commands(live: &LiveState) -> [Option<AppCommand>; 2] {
    [
        (live.paused && live.following).then_some(AppCommand::SetLiveFollow(false)),
        Some(AppCommand::ToggleLivePause),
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
                .placeholder("粘贴 HTTP-FLV、HTTP-fMP4、HLS、DASH、RTMP、RTSP 或 MoQ 地址")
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
                    && !stream_protocol(&self.url_input.read(cx).value())
                        .is_some_and(LiveProtocol::supports_strip)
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
            Control::Follow | Control::Freeze => {
                let commands = if matches!(action, Control::Follow) {
                    follow_commands(&tab.live)
                } else {
                    freeze_commands(&tab.live)
                };
                for command in commands.into_iter().flatten() {
                    self.services.dispatch(command, Some(window), cx);
                }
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
        let http = protocol.is_some_and(LiveProtocol::supports_strip);
        let warning = if self.strip_transport && http {
            "保留媒体和播放清单。采集后无法恢复 HTTP 请求、响应、分块和尾部字段。"
        } else if http {
            "保留完整 HTTP 字节。查看时可随时隐藏传输层。"
        } else if invalid {
            "请检查协议和主机名。支持 HTTP-FLV、HTTP-fMP4、HLS、DASH、RTMP、RTSP 和 MoQ。"
        } else {
            "直播会在新来源中打开。达到容量或记录数上限时停止接收，已收数据仍可查看。"
        };
        let strip = Checkbox::new("live-strip-transport")
            .small()
            .flex_none()
            .label("仅采集媒体层")
            .checked(self.strip_transport)
            .disabled(pending)
            .tooltip("Strip transport · 不保存 HTTP 传输层字节，仅对本次连接生效")
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.strip_transport = *checked;
                cx.notify();
            }));
        let header = Self::row()
            .child(
                div()
                    .flex_none()
                    .text_color(colors::text_secondary())
                    .child("直播地址"),
            )
            .child(
                div().flex_1().min_w(px(136.)).child(
                    Input::new(&self.url_input)
                        .aria_label("直播地址")
                        .small()
                        .mask_toggle()
                        .readonly(pending),
                ),
            )
            .when_some(protocol, |el, p| {
                el.child(StatusBadge::new(protocol_label(p)).config())
            })
            .child(
                primary("live-connect-btn")
                    .label(if pending { "正在连接…" } else { "连接" })
                    .tooltip("在新来源打开直播 · Enter")
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, w, cx| this.connect_current_url(w, cx))),
            )
            .child(
                tool("live-cancel-btn")
                    .label(if pending { "隐藏" } else { "取消" })
                    .tooltip(if pending {
                        "在后台继续连接"
                    } else {
                        "丢弃地址并关闭 · Esc"
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.services
                            .dispatch(AppCommand::ToggleLiveBar, Some(w), cx)
                    })),
            );
        div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .child(header)
            .child(
                Self::row().when(http, |el| el.child(strip)).child(
                    readout("capture-retention", warning)
                        .flex_1()
                        .min_w(px(122.))
                        .text_color(if invalid || self.strip_transport {
                            colors::warning()
                        } else {
                            colors::text_secondary()
                        })
                        .child(warning),
                ),
            )
    }

    fn row() -> gpui::Div {
        div()
            .min_h(metrics().control + px(10.))
            .py_1()
            .flex_none()
            .w_full()
            .px_3()
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_2()
            .gap_y_1()
            .text_size(metrics().small)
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
            tab.session.supports_http_mapping(),
            !tab.session.transport.is_empty(),
            tab.transport_view,
        );
        let usage = store.active_capture_usage().map(budget);
        let position = tab
            .inspected_frame()
            .filter(|_| running && (live.paused || !live.following));
        let detail =
            position.map_or_else(|| detail.clone(), |id| format!("查看 #{} · {detail}", id.0));
        let compact = width < px(980.) * crate::design::current().text_size.factor();
        let at_head = live.following && !live.paused;
        let control = |button: gpui_kit::component::button::Button, act: Control| {
            button.on_click(cx.listener(move |this, _, w, cx| this.control(id, act, w, cx)))
        };
        let label = format!("{badge} · {detail}");
        Self::row()
            .child(StatusBadge::new(badge).live(color))
            .child(
                readout("capture-status", label)
                    .flex_1()
                    .min_w(px(if compact { 130. } else { 190. }))
                    .truncate()
                    .text_color(colors::text_secondary())
                    .child(detail.clone())
                    .tooltip(move |w, cx| Tooltip::new(detail.clone()).build(w, cx)),
            )
            .when_some(usage, |el, (percent, explanation)| {
                let ink = if percent >= 80 {
                    colors::warning()
                } else {
                    colors::audio()
                };
                let label = if percent == 0 {
                    "采集额度 <1%".to_string()
                } else {
                    format!("采集额度 {percent}%")
                };
                el.child(
                    readout("live-budget", format!("{label} · {explanation}"))
                        .flex_none()
                        .flex()
                        .gap_1()
                        .items_center()
                        .text_color(ink)
                        .when(!compact, |el| {
                            el.child(
                                div()
                                    .w(px(60.))
                                    .h(px(5.))
                                    .rounded_sm()
                                    .overflow_hidden()
                                    .bg(colors::border())
                                    .child(
                                        div()
                                            .h_full()
                                            .bg(ink)
                                            .w(gpui::relative(percent as f32 / 100.)),
                                    ),
                            )
                        })
                        .child(label)
                        .tooltip(move |w, cx| Tooltip::new(explanation.clone()).build(w, cx)),
                )
            })
            .when_some(transport, |el, view| {
                if view == TransportView::NotCaptured {
                    return el.child(
                        readout(
                            "live-media-only",
                            "未采集 HTTP，重新连接时关闭仅采集媒体层才能查看",
                        )
                        .flex_none()
                        .child(StatusBadge::new("未采集 HTTP").config())
                        .tooltip(|w, cx| {
                            Tooltip::new(
                                "此来源缺少 HTTP 字节。重新连接时取消「仅采集媒体层」即可保留。",
                            )
                            .build(w, cx)
                        }),
                    );
                }
                el.child(
                    Checkbox::new(("live-strip-view", id.0 as usize))
                        .small()
                        .flex_none()
                        .label("隐藏 HTTP")
                        .checked(view == TransportView::MediaOnly)
                        .tooltip("仅影响当前视图。仍会采集 HTTP 字节，取消勾选即可显示。")
                        .on_click(cx.listener(move |this, checked: &bool, w, cx| {
                            if this.services.engine.read(cx).active_tab().id == id {
                                this.services.dispatch(
                                    AppCommand::SetStripTransport(*checked),
                                    Some(w),
                                    cx,
                                );
                            }
                        })),
                )
            })
            .when(connected, |el| {
                el.child(control(
                    action("live-follow-btn")
                        .label(if at_head {
                            "固定位置"
                        } else {
                            "回到实时"
                        })
                        .tooltip(if at_head {
                            "固定当前选择，界面继续更新已收数据"
                        } else {
                            "恢复界面更新，跟随最新可见帧"
                        })
                        .when(at_head, |btn| btn.outline())
                        .when(!at_head, |btn| btn.primary()),
                    Control::Follow,
                ))
                .child(control(
                    action("live-pause-btn")
                        .outline()
                        .icon(if live.paused {
                            IconName::Play
                        } else {
                            IconName::Pause
                        })
                        .label(if live.paused {
                            "恢复更新"
                        } else {
                            "冻结快照"
                        })
                        .tooltip(if live.paused {
                            "显示后台已收数据，保留当前查看位置"
                        } else {
                            "停止更新界面，后台继续接收直到达到上限"
                        }),
                    Control::Freeze,
                ))
                .when(keyframe, |el| {
                    el.child(control(
                        tool("live-idr-btn")
                            .label("请求关键帧")
                            .tooltip("向服务器请求一张新的关键帧"),
                        Control::Keyframe,
                    ))
                })
            })
            .when(running, |el| {
                el.child(control(
                    action("live-stop-btn")
                        .danger()
                        .icon(IconName::Square)
                        .label("停止采集")
                        .tooltip("结束接收，保留最后一份快照供回看"),
                    Control::Stop,
                ))
            })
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
    fn strip_capture_is_opt_in_for_http_media_protocols() {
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
                    strip_transport: expected != LiveProtocol::Moq,
                })
            );
        }
    }

    #[test]
    fn strip_view_distinguishes_hidden_records_from_an_omitted_capture() {
        use TransportView::{Full, MediaOnly, NotCaptured};

        assert_eq!(capture_transport_view(true, false, Full), None);
        assert_eq!(
            capture_transport_view(true, false, NotCaptured),
            Some(NotCaptured)
        );
        for view in [Full, MediaOnly] {
            assert_eq!(capture_transport_view(true, true, view), Some(view));
            assert_eq!(capture_transport_view(false, true, view), None);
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
        assert!(failure_reason(analyzer_live::errors::MISSING_INIT).contains("moov"));
        assert!(failure_reason(analyzer_live::errors::MISSING_FRAGMENT).contains("moof"));
        let error = failure_reason(&format!("Connection refused for {url}"));
        assert_eq!(error, "服务器拒绝连接");
        assert_eq!(
            failure_reason("HTTP-FLV request returned HTTP 403 Forbidden"),
            "服务器返回 HTTP 403"
        );
        assert_eq!(
            failure_reason("HTTP-fMP4 request returned HTTP 404 Not Found"),
            "服务器返回 HTTP 404"
        );
        assert_eq!(
            failure_reason("HLS request returned HTTP 401 Unauthorized"),
            "服务器返回 HTTP 401"
        );
        assert_eq!(
            failure_reason("DASH request returned HTTP 503 Service Unavailable"),
            "服务器返回 HTTP 503"
        );
    }

    #[test]
    fn restoring_a_snapshot_never_follows_unless_go_live_was_chosen() {
        let mut live = LiveState::default();
        live.is_live = true;
        live.following = true;
        live.paused = true;
        assert_eq!(
            follow_commands(&live),
            [
                Some(AppCommand::ToggleLivePause),
                Some(AppCommand::SetLiveFollow(true))
            ]
        );
        assert_eq!(
            freeze_commands(&live),
            [
                Some(AppCommand::SetLiveFollow(false)),
                Some(AppCommand::ToggleLivePause)
            ]
        );
        live.following = false;
        assert_eq!(
            follow_commands(&live),
            [
                Some(AppCommand::ToggleLivePause),
                Some(AppCommand::SetLiveFollow(true)),
            ]
        );
        assert_eq!(
            freeze_commands(&live),
            [None, Some(AppCommand::ToggleLivePause)]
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
        assert!(budget(usage).1.contains("81 / 100"));
        assert!(budget(usage).1.contains("协议字节"));
    }

    #[test]
    fn indexed_size_does_not_double_count_an_http_chunk_and_its_flv_tags() {
        let snapshot = (7, 7, 2488);
        // Budget includes transport records and the FLV representation.
        let streaming = LiveStatus::Streaming {
            frames: 7,
            packets: 7,
            bytes: 5245,
        };
        let mut live = LiveState::default();
        live.is_live = true;
        for following in [true, false] {
            live.following = following;
            let (_, _, detail) = capture_feedback(&streaming, &live, true, snapshot);
            assert!(detail.ends_with("已索引 2.4 KiB"));
            assert!(!detail.contains("5.1 KiB"));
        }
        live.is_live = false;
        let stopped = LiveStatus::Stopped {
            frames: 7,
            packets: 7,
            bytes: 5245,
        };
        assert!(
            capture_feedback(&stopped, &live, false, snapshot)
                .2
                .ends_with("已索引 2.4 KiB")
        );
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
        assert_eq!(badge, "已冻结");
        assert!(detail.contains("仍在接收") && detail.contains("12 条记录"));
        assert!(detail.contains("快照 7 条 · 已索引 1.0 KiB"));
        let stopped = LiveStatus::Stopped {
            frames: 12,
            packets: 31,
            bytes: 4096,
        };
        live.is_live = false;
        assert_eq!(
            capture_feedback(&paused, &live, true, snapshot).0,
            "正在收尾"
        );
        assert_eq!(
            capture_feedback(&stopped, &live, true, snapshot).0,
            "正在收尾"
        );
        let (badge, _, detail) = capture_feedback(&stopped, &live, false, snapshot);
        assert_eq!(badge, "已停止");
        assert_eq!(detail, "保留 7 条记录 · 16 个包 · 已索引 1.0 KiB");
        let limit = LiveStatus::Failed("Capture limit reached (123 bytes)".to_owned());
        assert_eq!(
            capture_feedback(&limit, &live, false, snapshot).0,
            "已达上限"
        );
    }
}
