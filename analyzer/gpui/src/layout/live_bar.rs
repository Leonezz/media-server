use std::borrow::Cow;

use analyzer_app::{AppCommand, LiveState, SessionId, TransportView};
use analyzer_live::{
    CaptureIssue, CaptureUsage, LiveProtocol, LiveStatus, LiveUrlResolution, resolve_url_for_ui,
};
use gpui::{
    Anchor, App, AppContext as _, Context, Entity, Focusable as _, Hsla, IntoElement,
    ParentElement, Render, StatefulInteractiveElement as _, Styled, Subscription, Window,
    assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::ButtonVariants as _,
    checkbox::Checkbox,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    tooltip::Tooltip,
};
use rust_i18n::t;

use crate::{
    components::{StatusBadge, action, primary, readout, tool},
    design::{colors, metrics},
    stores::AppServices,
};

fn connect_command(
    raw: &str,
    selected_http: Option<LiveProtocol>,
    strip_transport: bool,
) -> Option<AppCommand> {
    let trimmed = raw.trim();
    let LiveUrlResolution::Ready { protocol, .. } = resolve_url_for_ui(trimmed, selected_http)
    else {
        return None;
    };
    Some(AppCommand::StartLiveCapture {
        url: trimmed.to_owned(),
        protocol: Some(protocol),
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
    t!("live_counts", records = frames, packets = packets).into_owned()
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
        t!(
            "live_limits",
            bytes = capacity(usage.bytes),
            limit = capacity(limits.max_bytes),
            records = usage.records,
            max_records = limits.max_records
        )
        .into_owned(),
    )
}

// Never put free-form protocol errors (which may quote a signed URL or server
// response) in a label or tooltip.
fn failure_reason(error: &CaptureIssue) -> String {
    crate::stores::engine_store::capture_reason(&rust_i18n::locale(), error)
}

fn capture_feedback(
    status: &LiveStatus,
    live: &LiveState,
    attached: bool,
    snapshot: (usize, usize, usize),
) -> (Cow<'static, str>, Hsla, String) {
    // The adapter retains the handle until it has delivered the last snapshot.
    if (!status.is_terminal() && !live.is_live) || (status.is_terminal() && attached) {
        return (
            t!("live_finishing"),
            colors::warning(),
            t!("live_publishing").into(),
        );
    }
    // LiveStatus.bytes is the capture budget, which can count a chunk and
    // its reconstructed tags. Keep the visible byte count on the indexed
    // source before and after stop, including while publication is frozen.
    let (indexed_frames, indexed_packets, indexed_bytes) = snapshot;
    let size = capacity(indexed_bytes);
    let retained = || {
        t!(
            "live_indexed",
            size = size,
            received = counts(indexed_frames, indexed_packets)
        )
        .into_owned()
    };
    match status {
        LiveStatus::Connecting => (
            t!("live_connecting"),
            colors::warning(),
            t!("live_waiting").into(),
        ),
        LiveStatus::Streaming {
            frames, packets, ..
        }
        | LiveStatus::Paused {
            frames, packets, ..
        } => {
            let received = counts(*frames, *packets);
            if live.paused {
                (
                    t!("live_frozen"),
                    colors::warning(),
                    t!(
                        "live_frozen_progress",
                        received = received,
                        frames = indexed_frames,
                        size = size
                    )
                    .into_owned(),
                )
            } else if live.following {
                (
                    t!("live_following"),
                    colors::audio(),
                    t!("live_progress", received = received, size = size).into_owned(),
                )
            } else {
                (
                    t!("live_held"),
                    colors::accent(),
                    t!("live_held_progress", received = received, size = size).into_owned(),
                )
            }
        }
        LiveStatus::Stopped { .. } => (
            t!("live_stopped"),
            colors::text_secondary(),
            t!("live_retained", size = retained()).into_owned(),
        ),
        LiveStatus::Failed(CaptureIssue::Limit { .. }) => (
            t!("live_full"),
            colors::warning(),
            t!("live_limited", size = retained()).into_owned(),
        ),
        LiveStatus::Failed(error) => (
            t!("live_interrupted"),
            colors::danger(),
            t!(
                "live_failure",
                reason = failure_reason(error),
                retained = retained()
            )
            .into_owned(),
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
    http_protocol: Option<LiveProtocol>,
    strip_transport: bool,
    _subscriptions: Vec<Subscription>,
}

impl LiveBar {
    pub fn new(services: AppServices, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("live_placeholder"))
                .masked(true)
        });

        let mut was_open = false;
        let mut was_pending = false;
        let sub_store = cx.observe_in(&services.engine, window, move |this, store, window, cx| {
            let engine = &store.read(cx).engine;
            let pending = engine.live_start_pending();
            let open = engine.live_bar_open;
            if (was_open && !open) || (was_pending && !pending) {
                this.http_protocol = None;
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
        let language = cx.observe_global_in::<crate::platform::language::LanguageSettings>(
            window,
            |this, window, cx| {
                this.url_input.update(cx, |input, cx| {
                    input.set_placeholder(t!("live_placeholder"), window, cx);
                });
            },
        );

        Self {
            services,
            url_input,
            http_protocol: None,
            strip_transport: false,
            _subscriptions: vec![sub_store, sub_input, language],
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
        let Some(command) = connect_command(
            &self.url_input.read(cx).value(),
            self.http_protocol,
            self.strip_transport,
        ) else {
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
                    && !matches!(
                        resolve_url_for_ui(&self.url_input.read(cx).value(), self.http_protocol),
                        LiveUrlResolution::Ready { protocol, .. } if protocol.supports_strip()
                    )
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
        let trimmed = url.trim();
        let resolution =
            (!trimmed.is_empty()).then(|| resolve_url_for_ui(trimmed, self.http_protocol));
        let resolved_protocol = match resolution {
            Some(LiveUrlResolution::Ready { protocol, .. }) => Some(protocol),
            _ => None,
        };
        let needs_protocol = matches!(
            resolution,
            Some(LiveUrlResolution::NeedsHttpProtocol { .. })
        );
        let invalid = matches!(resolution, Some(LiveUrlResolution::Invalid));
        let strip_supported = resolved_protocol.is_some_and(LiveProtocol::supports_strip);
        let http_choices = match resolution {
            Some(LiveUrlResolution::NeedsHttpProtocol { choices }) => Some(choices),
            Some(LiveUrlResolution::Ready { http_choices, .. }) if !http_choices.is_empty() => {
                Some(http_choices)
            }
            None => Some(analyzer_live::choices_for_scheme("https")),
            _ => None,
        };
        let enabled = resolved_protocol.is_some() && !pending;
        let warning = if self.strip_transport && strip_supported {
            t!("live_strip_help")
        } else if strip_supported {
            t!("live_keep_help")
        } else if needs_protocol {
            t!("live_protocol_required")
        } else if invalid {
            t!("live_invalid")
        } else {
            t!("live_help")
        };
        let strip = Checkbox::new("live-strip-transport")
            .small()
            .flex_none()
            .label(gpui::SharedString::from(t!("live_strip")))
            .checked(self.strip_transport)
            .disabled(pending)
            .tooltip(t!("live_strip_hint"))
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.strip_transport = *checked;
                cx.notify();
            }));
        let protocol_control = if let Some(choices) = http_choices {
            let selected = self.http_protocol.filter(|p| choices.contains(p));
            let label = selected
                .map(LiveProtocol::label)
                .map(Cow::Borrowed)
                .unwrap_or_else(|| t!("live_protocol_select"));
            let btn = action("live-protocol-btn")
                .outline()
                .dropdown_caret(true)
                .label(label)
                .tooltip(t!("live_protocol_hint"))
                .disabled(pending);
            if pending {
                Some(btn.into_any_element())
            } else {
                let owner = cx.weak_entity();
                Some(
                    btn.dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
                        for &choice in &choices {
                            let owner = owner.clone();
                            menu = menu.item(
                                PopupMenuItem::new(choice.label())
                                    .checked(selected == Some(choice))
                                    .on_click(move |_, _, cx| {
                                        let _ = owner.update(cx, |this, cx| {
                                            this.http_protocol = Some(choice);
                                            if !choice.supports_strip() {
                                                this.strip_transport = false;
                                            }
                                            cx.notify();
                                        });
                                    }),
                            );
                        }
                        menu
                    })
                    .into_any_element(),
                )
            }
        } else {
            resolved_protocol.map(|p| StatusBadge::new(p.label()).config().into_any_element())
        };
        let header = Self::row()
            .child(
                div()
                    .flex_none()
                    .text_color(colors::text_secondary())
                    .child(t!("live_url")),
            )
            .child(
                div().flex_1().min_w(px(136.)).child(
                    Input::new(&self.url_input)
                        .aria_label(t!("live_url"))
                        .small()
                        .mask_toggle()
                        .readonly(pending),
                ),
            )
            .when_some(protocol_control, |el, control| el.child(control))
            .child(
                primary("live-connect-btn")
                    .label(if pending {
                        t!("live_connecting_progress")
                    } else {
                        t!("stage_connection")
                    })
                    .tooltip(t!("live_open"))
                    .disabled(!enabled)
                    .on_click(cx.listener(|this, _, w, cx| this.connect_current_url(w, cx))),
            )
            .child(
                tool("live-cancel-btn")
                    .label(if pending {
                        t!("filter_bar_hide")
                    } else {
                        t!("export_cancel")
                    })
                    .tooltip(if pending {
                        t!("live_background")
                    } else {
                        t!("live_close")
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
                Self::row()
                    .when(strip_supported, |el| el.child(strip))
                    .child(
                        readout("capture-retention", warning.clone())
                            .flex_1()
                            .min_w(px(122.))
                            .text_color(
                                if invalid
                                    || needs_protocol
                                    || (self.strip_transport && strip_supported)
                                {
                                    colors::warning()
                                } else {
                                    colors::text_secondary()
                                },
                            )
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
        let keyframe = protocol.is_some_and(|p| p.request_keyframe);
        let transport = capture_transport_view(
            tab.session.supports_wire_mapping(),
            !tab.session.transport.is_empty(),
            tab.transport_view,
        );
        let usage = store.active_capture_usage().map(budget);
        let position = tab
            .inspected_frame()
            .filter(|_| running && (live.paused || !live.following));
        let detail = position.map_or_else(
            || detail.clone(),
            |id| t!("live_view", position = detail, record = id.0).into_owned(),
        );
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
                    t!("live_low_usage").into_owned()
                } else {
                    t!("live_usage", percent = percent).into_owned()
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
                        readout("live-media-only", t!("live_no_http_hint"))
                            .flex_none()
                            .child(StatusBadge::new(t!("live_no_http")).config())
                            .tooltip(|w, cx| {
                                Tooltip::new(gpui::SharedString::from(t!("live_reconnect")))
                                    .build(w, cx)
                            }),
                    );
                }
                el.child(
                    Checkbox::new(("live-strip-view", id.0 as usize))
                        .small()
                        .flex_none()
                        .label(gpui::SharedString::from(t!("live_hide_http")))
                        .checked(view == TransportView::MediaOnly)
                        .tooltip(t!("live_hide_hint"))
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
                            t!("live_hold")
                        } else {
                            t!("live_resume_live")
                        })
                        .tooltip(if at_head {
                            t!("live_hold_hint")
                        } else {
                            t!("live_resume_hint")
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
                            t!("live_resume")
                        } else {
                            t!("live_freeze")
                        })
                        .tooltip(if live.paused {
                            t!("live_resume_data")
                        } else {
                            t!("live_freeze_hint")
                        }),
                    Control::Freeze,
                ))
                .when(keyframe, |el| {
                    el.child(control(
                        tool("live-idr-btn")
                            .label(t!("live_keyframe"))
                            .tooltip(t!("live_keyframe_hint")),
                        Control::Keyframe,
                    ))
                })
            })
            .when(running, |el| {
                el.child(control(
                    action("live-stop-btn")
                        .danger()
                        .icon(IconName::Square)
                        .label(t!("live_stop"))
                        .tooltip(t!("live_stop_hint")),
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
    fn strip_capture_requires_explicit_http_protocol_selection() {
        for (scheme, expected) in [
            ("rtmp", analyzer_inputs::protocols::RTMP),
            ("rtmps", analyzer_inputs::protocols::RTMP),
            ("rtsp", analyzer_inputs::protocols::RTSP),
            ("rtsps", analyzer_inputs::protocols::RTSP),
            ("moq", analyzer_inputs::protocols::MOQ),
            ("moqt", analyzer_inputs::protocols::MOQ),
        ] {
            let url = format!("{scheme}://example.org/live?name=test");
            for checked in [false, true] {
                assert_eq!(
                    connect_command(&format!("  {url}  "), None, checked),
                    Some(AppCommand::StartLiveCapture {
                        url: url.clone(),
                        protocol: Some(expected),
                        strip_transport: false,
                    })
                );
            }
        }
        assert_eq!(
            connect_command("invalid", Some(analyzer_inputs::protocols::HTTP_FLV), true),
            None
        );

        for url in [
            "http://example.org/fmp4/v1/live/cam.mp4",
            "https://example.org/live/cam.fmp4?token=secret",
            "http://example.org/hls/v1/live/cam/master.m3u8?token=secret",
            "http://example.org/dash/v1/live/cam/manifest.mpd?token=secret",
            "https://example.org:4443/moq/live/cam",
        ] {
            assert_eq!(connect_command(url, None, true), None, "{url}");
        }

        // Plain http:// rejects MoQ; https:// accepts MoQ with strip_transport disabled.
        assert_eq!(
            connect_command(
                "http://example.org:4443/moq/live/cam",
                Some(analyzer_inputs::protocols::MOQ),
                true
            ),
            None
        );
        assert_eq!(
            connect_command(
                "https://example.org:4443/moq/live/cam",
                Some(analyzer_inputs::protocols::MOQ),
                true
            ),
            Some(AppCommand::StartLiveCapture {
                url: "https://example.org:4443/moq/live/cam".to_owned(),
                protocol: Some(analyzer_inputs::protocols::MOQ),
                strip_transport: false,
            })
        );

        for (url, chosen) in [
            (
                "http://example.org/fmp4/v1/live/cam.mp4",
                analyzer_inputs::protocols::HTTP_FLV,
            ),
            (
                "https://example.org/live/cam.flv?token=secret",
                analyzer_inputs::protocols::HTTP_FMP4,
            ),
            (
                "http://example.org/hls/v1/live/cam/master.m3u8?token=secret",
                analyzer_inputs::protocols::HLS,
            ),
            (
                "http://example.org/dash/v1/live/cam/manifest.mpd?token=secret",
                analyzer_inputs::protocols::DASH,
            ),
        ] {
            assert_eq!(
                connect_command(url, Some(chosen), true),
                Some(AppCommand::StartLiveCapture {
                    url: url.to_owned(),
                    protocol: Some(chosen),
                    strip_transport: true,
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
        assert_eq!(
            resolve_url_for_ui(url, None),
            LiveUrlResolution::Ready {
                protocol: analyzer_inputs::protocols::RTSP,
                http_choices: vec![]
            }
        );
        assert_eq!(
            resolve_url_for_ui("rtsp://viewer", None),
            LiveUrlResolution::Ready {
                protocol: analyzer_inputs::protocols::RTSP,
                http_choices: vec![]
            }
        );
        for invalid in ["", "not a URL", "ftp://example.org/private", "rtsp:///path"] {
            assert_eq!(
                resolve_url_for_ui(invalid, None),
                LiveUrlResolution::Invalid
            );
        }
        assert!(failure_reason(&CaptureIssue::MissingInit).contains("moov"));
        assert!(failure_reason(&CaptureIssue::MissingFragment).contains("moof"));
        assert_eq!(
            failure_reason(&CaptureIssue::Refused),
            t!("capture_refused")
        );
        for status in [401, 403, 404, 503] {
            assert_eq!(
                failure_reason(&CaptureIssue::HttpStatus(status)),
                t!("capture_status", status = status).into_owned()
            );
        }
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
        assert!(budget(usage).1.contains("protocol bytes"));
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
            assert!(detail.ends_with("Indexed 2.4 KiB"));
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
                .ends_with("Indexed 2.4 KiB")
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
        assert_eq!(badge, "Frozen");
        assert!(detail.contains("Receiving") && detail.contains("Records: 12"));
        assert!(detail.contains("Snapshot records: 7 · Indexed 1.0 KiB"));
        let stopped = LiveStatus::Stopped {
            frames: 12,
            packets: 31,
            bytes: 4096,
        };
        live.is_live = false;
        assert_eq!(
            capture_feedback(&paused, &live, true, snapshot).0,
            "Finishing"
        );
        assert_eq!(
            capture_feedback(&stopped, &live, true, snapshot).0,
            "Finishing"
        );
        let (badge, _, detail) = capture_feedback(&stopped, &live, false, snapshot);
        assert_eq!(badge, "Stopped");
        assert_eq!(
            detail,
            "Retained Records: 7 · Packets: 16 · Indexed 1.0 KiB"
        );
        let limit = LiveStatus::Failed(CaptureIssue::Limit {
            max_bytes: 123,
            max_records: 20,
        });
        assert_eq!(
            capture_feedback(&limit, &live, false, snapshot).0,
            "Limit reached"
        );
    }
}
