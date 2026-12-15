use analyzer_app::{AppCommand, SessionState};
use analyzer_core::EntityAnchor;
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, Render, StatefulInteractiveElement,
    Styled, Subscription, Window, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    tooltip::Tooltip,
};

use crate::{design::colors, stores::AppServices};

pub struct StatusBar {
    services: AppServices,
    _subscription: Subscription,
}

impl StatusBar {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            _subscription: subscription,
        }
    }
}

fn selection_label(tab: &SessionState) -> String {
    match tab.selection.anchor {
        EntityAnchor::ContainerHeader => "Container header".to_owned(),
        EntityAnchor::TrackTime { track, pts_us } => format!(
            "Track {} · {} · Gap",
            track.0,
            analyzer_app::format_micros(pts_us)
        ),
        EntityAnchor::SourceBytes(start) => format!(
            "{} · 0x{start:X}",
            tab.inspect_view
                .as_ref()
                .map_or("Source", |v| v.label.as_str())
        ),
        EntityAnchor::TrackConfig(id) => format!("Track #{} configuration", id.0),
        EntityAnchor::Frame(id) => format!("Frame #{}", id.0),
        EntityAnchor::Packet(id) => format!("Packet #{}", id.0),
        EntityAnchor::SubUnit(id) => format!("Sub-unit #{}", id.0),
        EntityAnchor::Signaling(id) => format!("Signaling #{}", id.0),
        EntityAnchor::Transport(id) => {
            let mut label = format!("Transport #{}", id.0);
            if let Some(packet) = tab.inspected_packet() {
                label += &format!(" › Packet #{}", packet.0);
            }
            if let Some(frame) = tab.inspected_frame() {
                label += &format!(" › Frame #{}", frame.0);
            }
            label
        }
        EntityAnchor::Issue(id) => {
            format!("Problem {} of {}", id.0 + 1, tab.session.diagnostics.len())
        }
    }
}

impl Render for StatusBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let status = store
            .engine
            .status_message
            .as_ref()
            .or(tab.export_status.as_ref());
        let retry = store.engine.status_message.is_none()
            && tab.export_status.as_ref().is_some_and(|(_, error)| *error)
            && store.can_retry_save();
        let sid = tab.id;
        let selection = selection_label(tab);
        let hidden = tab
            .inspected_frame()
            .is_some_and(|frame| !tab.frame_visible(frame));
        let width = window.viewport_size().width / crate::design::current().text_size.factor();
        let hint = if !store.engine.live_bar_open && store.engine.live_start_pending() {
            "Starting a live stream…"
        } else if store.engine.editing_input {
            "Esc  Return to workbench"
        } else if tab.live.is_live && tab.live.paused {
            if tab.live.following {
                "Resume live to catch up · Pin selection to keep your place"
            } else {
                "Resume view keeps your selection · Go live jumps to the latest visible frame"
            }
        } else if tab.live.is_live && tab.session.frames.is_empty() {
            "Waiting for media · Stop to keep the captured data"
        } else if tab.live.is_live && tab.filter.visible_frame_ids.is_empty() {
            "No visible frames · Check the query and hidden tracks"
        } else if tab.live.is_live && tab.live.following {
            "Select a frame to pin it while capture continues"
        } else if tab.live.is_live {
            "Go live to follow the latest visible frame"
        } else if tab.session.frames.is_empty() && store.active_live_status().is_some() {
            "No media frames captured · Open Live to start another stream"
        } else if tab.session.frames.is_empty() {
            "Drop a recording or capture here to inspect it"
        } else if width < px(550.) {
            "F6  Region      ⌘K  Commands"
        } else if !store.single_keys {
            "← →  Frame      ⌥← →  History      F6  Region      ⌘K  Commands"
        } else if width < px(900.) {
            "1–5  Views      [ ]  Frame      F  Focus      F6  Region      /  Commands"
        } else {
            "1–5  Views      [ ]  Frame      ⇧[ ]  Problem      M  Mark      F  Focus      F6  Region      /  Commands"
        };

        div()
            .h(px(26.))
            .flex_none()
            .w_full()
            .px_3()
            .bg(colors::bg_panel())
            .border_t_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .gap_3()
            .text_xs()
            .text_color(colors::text_secondary())
            .child(
                div()
                    .id("selected-position")
                    .role(gpui::Role::Label)
                    .aria_label(selection.clone())
                    .flex_none()
                    .text_color(colors::text_primary())
                    .child(selection),
            )
            .when_some(
                tab.aligned_from.and_then(|id| {
                    let frame = tab.inspected_frame()?;
                    let delta = tab
                        .session
                        .frame_time(frame)?
                        .micros()
                        .saturating_sub(tab.session.frame_time(id)?.micros());
                    let relation = if delta != 0
                        && tab.session.audio_duration_us(frame).is_none()
                        && tab.session.frame(frame)?.duration_ms.is_none()
                    {
                        "Previous PTS"
                    } else {
                        "Aligned"
                    };
                    let sign = if delta > 0 { "+" } else { "" };
                    Some(format!(
                        "{relation} · {sign}{} from #{}",
                        analyzer_app::format_micros(delta),
                        id.0
                    ))
                }),
                |el, text| el.child(div().flex_none().text_color(colors::accent()).child(text)),
            )
            .when(hidden, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(colors::warning())
                        .child("Frame hidden by filter"),
                )
            })
            .when_some(tab.frame_range(), |el, (first, last)| {
                el.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(colors::config())
                        .child(format!("Range #{first}–#{last}")),
                )
            })
            .when(status.is_some(), |el| el.child(div().flex_1()))
            .when_some(status, |el, (message, is_error)| {
                let services = self.services.clone();
                let full = message.clone();
                el.child(
                    div()
                        .id("status-message")
                        .role(gpui::Role::Label)
                        .aria_label(message.clone())
                        .min_w_0()
                        .truncate()
                        .text_color(if *is_error {
                            colors::danger()
                        } else {
                            colors::audio()
                        })
                        .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                        .child(message.clone()),
                )
                .when(retry, |el| {
                    let engine = services.engine.clone();
                    el.child(
                        Button::new("retry-save")
                            .xsmall()
                            .outline()
                            .flex_none()
                            .label("Retry save…")
                            .tooltip("Choose another destination for the same snapshot and range")
                            .on_click(move |_, _, cx| {
                                engine.update(cx, |store, cx| store.retry_save(sid, cx));
                            }),
                    )
                })
                .child(
                    Button::new("dismiss-status")
                        .xsmall()
                        .ghost()
                        .icon(IconName::X)
                        .tooltip("Dismiss message")
                        .on_click(move |_, window, cx| {
                            services.dispatch(AppCommand::ClearStatus, Some(window), cx);
                        }),
                )
            })
            .when(status.is_none(), |el| {
                el.child(div().flex_1().min_w_0().text_right().truncate().child(hint))
            })
    }
}
