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

use crate::{stores::AppServices, theme::colors};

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
        EntityAnchor::TrackConfig(id) => format!("Track #{} configuration", id.0),
        EntityAnchor::Frame(id) => format!("Frame #{}", id.0),
        EntityAnchor::Packet(id) => format!("Packet #{}", id.0),
        EntityAnchor::SubUnit(id) => format!("Sub-unit #{}", id.0),
        EntityAnchor::Signaling(id) => format!("Signaling #{}", id.0),
        EntityAnchor::Issue(id) => {
            format!("Problem {} of {}", id.0 + 1, tab.session.diagnostics.len())
        }
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let hidden = tab
            .selection
            .selected_frame
            .is_some_and(|frame| !tab.frame_visible(frame));
        let hint = if !store.engine.live_bar_open && store.engine.live_start_pending() {
            "Starting a live stream…"
        } else if store.engine.editing_input {
            "Esc  Return to workbench"
        } else if tab.normalized_mark_range().is_some() {
            "I  Set in     O  Set out     Shift X  Clear range"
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
            "Go live to follow the latest visible video frame"
        } else if tab.session.frames.is_empty() && store.active_live_status().is_some() {
            "No media frames captured · Open Live to start another stream"
        } else if tab.session.frames.is_empty() {
            "Drop a recording or capture here to inspect it"
        } else {
            "← →  Frame     Shift ← →  Keyframe     [ ]  Problem     I O  Mark range"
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
                    .flex_none()
                    .text_color(colors::text_primary())
                    .child(selection_label(tab)),
            )
            .when(hidden, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(colors::warn_amber())
                        .child("Frame hidden by filter"),
                )
            })
            .when_some(tab.normalized_mark_range(), |el, (start, end)| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(colors::config_cyan())
                        .child(format!(
                            "Marked #{}–{} · {} frames",
                            start,
                            end,
                            end - start + 1
                        )),
                )
            })
            .child(div().flex_1())
            .when_some(
                store.engine.status_message.as_ref(),
                |el, (message, is_error)| {
                    let services = self.services.clone();
                    let full = message.clone();
                    el.child(
                        div()
                            .id("status-message")
                            .min_w_0()
                            .truncate()
                            .text_color(if *is_error {
                                colors::error_crimson()
                            } else {
                                colors::audio_emerald()
                            })
                            .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                            .child(message.clone()),
                    )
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
                },
            )
            .when(store.engine.status_message.is_none(), |el| {
                el.child(div().min_w_0().truncate().child(hint))
            })
    }
}
