use std::borrow::Cow;

use super::system::SystemStatus;
use crate::{
    components::{action, icon_button, keycap, tool, workspace::status_strip},
    design::colors,
    stores::AppServices,
};
use analyzer_app::{AppCommand, SessionState};
use analyzer_core::EntityAnchor;
use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Window, assets::IconName, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::tooltip::Tooltip;
use rust_i18n::t;

pub struct StatusBar {
    services: AppServices,
    system: Entity<SystemStatus>,
    _subscription: Subscription,
}

impl StatusBar {
    pub fn new(
        services: AppServices,
        system: Entity<SystemStatus>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            system,
            _subscription: subscription,
        }
    }
}

pub(super) fn anchor_label(
    anchor: EntityAnchor,
    frame: Option<analyzer_core::FrameId>,
    analysis: Option<analyzer_core::AnalysisKey>,
) -> String {
    use analyzer_core::AnalysisEntity;
    use analyzer_playback::VideoSelection;
    let selected = match analysis.map(|key| key.entity) {
        Some(AnalysisEntity::Picture(id)) => Some(VideoSelection::Picture(id)),
        Some(AnalysisEntity::Display(id)) => Some(VideoSelection::Display(id)),
        Some(AnalysisEntity::Action(id)) => Some(VideoSelection::Action(id)),
        _ => None,
    };
    if let Some((frame, selection)) = frame.zip(selected) {
        let pin = analyzer_app::VideoPin { frame, selection };
        return t!("status_frame", frame = pin.label()).into_owned();
    }
    match anchor {
        EntityAnchor::ContainerHeader => t!("status_container").into(),
        EntityAnchor::TrackTime { track, pts_us } => t!(
            "status_gap",
            track = track.0,
            time = analyzer_app::format_micros(pts_us)
        )
        .into_owned(),
        EntityAnchor::SourceBytes(start) => t!("status_bytes", offset = start : {:X}).into_owned(),
        EntityAnchor::TrackConfig(id) => t!("status_config", track = id.0).into_owned(),
        EntityAnchor::Frame(id) => t!("status_frame", frame = id.0).into_owned(),
        EntityAnchor::Packet(id) => t!("status_packet", packet = id.0).into_owned(),
        EntityAnchor::SubUnit(id) => t!("status_unit", unit = id.0).into_owned(),
        EntityAnchor::Signaling(id) => t!("status_signal", signal = id.0).into_owned(),
        EntityAnchor::Transport(id) => t!("status_transport", transport = id.0).into_owned(),
        EntityAnchor::Issue(id) => t!("status_issue", issue = id.0 + 1).into_owned(),
    }
}

fn selection_label(tab: &SessionState) -> String {
    let mut label = anchor_label(
        tab.selection.anchor,
        tab.selection.selected_frame,
        tab.selection.analysis,
    );
    if let EntityAnchor::Transport(root) = tab.selection.anchor {
        if let Some(source) = tab.mounted_byte_record().filter(|&record| record != root) {
            label = t!("status_root", root = root.0, transport = source.0).into_owned();
        }
        if let Some(packet) = tab.inspected_packet() {
            label += &t!("status_path_packet", packet = packet.0);
        }
        if let Some(frame) = tab.inspected_frame() {
            label += &t!("status_path_frame", frame = frame.0);
        }
    }
    if tab.inspected_frame().is_some()
        && let Some((_, time)) = tab.presentation_position()
    {
        label += &format!("  ·  PTS {}", analyzer_app::format_micros(time));
    }
    label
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
        let settings = cx.global::<crate::platform::preferences::DesktopSettings>();
        let width = SystemStatus::remaining_width(window, settings.show_resources);
        let hint = if !store.engine.live_bar_open && store.engine.live_start_pending() {
            t!("open_connecting")
        } else if store.engine.editing_input {
            t!("status_escape")
        } else if tab.live.is_live && tab.live.paused {
            t!("status_resume")
        } else if tab.live.is_live && tab.session.frames.is_empty() {
            t!("status_waiting")
        } else if tab.live.is_live && tab.filter.visible_frame_ids.is_empty() {
            t!("status_no_visible")
        } else if tab.live.is_live && tab.live.following {
            t!("status_follow")
        } else if tab.live.is_live {
            t!("status_history")
        } else if tab.session.frames.is_empty() && store.active_live_status().is_some() {
            t!("status_no_media")
        } else if tab.session.frames.is_empty() {
            t!("status_drop")
        } else {
            "".into()
        };

        let context = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .overflow_hidden()
            .gap(px(6.))
            .when(
                settings.show_shortcuts && status.is_none() && hint.is_empty() && width >= px(560.),
                |el| {
                    let shortcut =
                        |id: &'static str,
                         key: &'static str,
                         label: Cow<'static, str>,
                         action: Box<dyn gpui::Action>| {
                            tool(id)
                                .px(px(3.))
                                .accessibility_label(label.clone())
                                .child(keycap(key))
                                .child(label)
                                .on_click(move |_, w, cx| {
                                    w.dispatch_action(action.boxed_clone(), cx)
                                })
                        };
                    el.child(shortcut(
                        "status-region",
                        "F6",
                        t!("status_regions"),
                        Box::new(crate::actions::NextRegion),
                    ))
                    .when(settings.single_keys && width >= px(820.), |el| {
                        el.child(shortcut(
                            "status-prev",
                            "[",
                            t!("status_previous"),
                            Box::new(crate::actions::PrevFrame),
                        ))
                        .child(shortcut(
                            "status-next",
                            "]",
                            t!("status_next"),
                            Box::new(crate::actions::NextFrame),
                        ))
                    })
                    .when(width >= px(710.), |el| {
                        el.child(shortcut(
                            "status-command",
                            if settings.single_keys { "/" } else { "⌘K" },
                            t!("status_commands"),
                            Box::new(crate::actions::OpenCommandPalette),
                        ))
                    })
                    .when(settings.single_keys && width >= px(1050.), |el| {
                        el.child(shortcut(
                            "status-help",
                            "?",
                            t!("status_shortcuts"),
                            Box::new(crate::actions::KeyboardHelp),
                        ))
                    })
                },
            )
            .when(status.is_none(), |el| {
                el.child(div().flex_1().min_w_0().truncate().child(hint))
            })
            .child(
                div()
                    .id("selected-position")
                    .role(gpui::Role::Label)
                    .aria_label(selection.clone())
                    .tooltip({
                        let full = selection.clone();
                        move |w, cx| Tooltip::new(full.clone()).build(w, cx)
                    })
                    .min_w_0()
                    .when(status.is_some(), |el| {
                        el.flex_none().max_w(gpui::relative(0.52))
                    })
                    .truncate()
                    .text_ellipsis_middle()
                    .text_color(colors::text_primary())
                    .child(selection),
            )
            .when_some(
                tab.alignment_origin().and_then(|(id, origin)| {
                    let frame = tab.inspected_frame()?;
                    let delta = tab.presentation_position()?.1.saturating_sub(origin);
                    let relation = if delta != 0
                        && tab.session.audio_duration_us(frame).is_none()
                        && tab.session.frame(frame)?.duration_ms.is_none()
                    {
                        t!("status_previous_pts")
                    } else {
                        t!("status_aligned")
                    };
                    let sign = if delta > 0 { "+" } else { "" };
                    Some(
                        t!(
                            "status_relation",
                            label = relation,
                            title = sign,
                            suffix = analyzer_app::format_micros(delta),
                            source = id.0
                        )
                        .into_owned(),
                    )
                }),
                |el, text| {
                    el.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(colors::accent())
                            .child(text),
                    )
                },
            )
            .when(hidden, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(colors::warning())
                        .child(t!("status_hidden")),
                )
            })
            .when_some(tab.frame_range(), |el, (first, last)| {
                el.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(colors::config())
                        .child(t!("status_range", first = first, last = last).into_owned()),
                )
            })
            .when_some(status, |el, (message, is_error)| {
                let services = self.services.clone();
                let message = message.current().to_owned();
                let full = message.clone();
                el.child(
                    div()
                        .id("status-message")
                        .role(gpui::Role::Label)
                        .aria_label(message.clone())
                        .flex_1()
                        .min_w_0()
                        .text_right()
                        .truncate()
                        .text_ellipsis_middle()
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
                        action("retry-save")
                            .outline()
                            .flex_none()
                            .label(t!("status_save"))
                            .tooltip(t!("status_save_hint"))
                            .on_click(move |_, _, cx| {
                                engine.update(cx, |store, cx| store.retry_save(sid, cx));
                            }),
                    )
                })
                .child(
                    icon_button("dismiss-status", IconName::X, t!("status_dismiss")).on_click(
                        move |_, window, cx| {
                            services.dispatch(AppCommand::ClearStatus, Some(window), cx);
                        },
                    ),
                )
            });
        status_strip().child(context).child(self.system.clone())
    }
}
