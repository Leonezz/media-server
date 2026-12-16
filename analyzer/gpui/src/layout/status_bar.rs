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

pub(super) fn anchor_label(anchor: EntityAnchor) -> String {
    match anchor {
        EntityAnchor::ContainerHeader => "容器头".into(),
        EntityAnchor::TrackTime { track, pts_us } => format!(
            "轨道 {} · {} · 空隙",
            track.0,
            analyzer_app::format_micros(pts_us)
        ),
        EntityAnchor::SourceBytes(start) => format!("来源字节 · 0x{start:X}"),
        EntityAnchor::TrackConfig(id) => format!("轨道 #{} 配置", id.0),
        EntityAnchor::Frame(id) => format!("帧 #{}", id.0),
        EntityAnchor::Packet(id) => format!("包 #{}", id.0),
        EntityAnchor::SubUnit(id) => format!("编码单元 #{}", id.0),
        EntityAnchor::Signaling(id) => format!("信令 #{}", id.0),
        EntityAnchor::Transport(id) => format!("传输 #{}", id.0),
        EntityAnchor::Issue(id) => format!("问题 {}", id.0 + 1),
    }
}

fn selection_label(tab: &SessionState) -> String {
    let mut label = anchor_label(tab.selection.anchor);
    if let EntityAnchor::Transport(root) = tab.selection.anchor {
        if let Some(source) = tab.mounted_byte_record().filter(|&record| record != root) {
            label = format!("树根传输 #{} · 字节来自传输 #{}", root.0, source.0);
        }
        if let Some(packet) = tab.inspected_packet() {
            label += &format!(" › 包 #{}", packet.0);
        }
        if let Some(frame) = tab.inspected_frame() {
            label += &format!(" › 帧 #{}", frame.0);
        }
    }
    if let Some(id) = tab.inspected_frame()
        && let Some(time) = tab.session.frame_time(id)
    {
        label += &format!("  ·  PTS {}", analyzer_app::format_micros(time.micros()));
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
        let width = SystemStatus::remaining_width(window);
        let hint = if !store.engine.live_bar_open && store.engine.live_start_pending() {
            "正在连接直播…"
        } else if store.engine.editing_input {
            "Esc  返回工作台"
        } else if tab.live.is_live && tab.live.paused {
            "恢复更新可保留选择，回到实时会定位到最新可见帧"
        } else if tab.live.is_live && tab.session.frames.is_empty() {
            "等待媒体数据 · 停止后保留已采集内容"
        } else if tab.live.is_live && tab.filter.visible_frame_ids.is_empty() {
            "没有可见帧，请检查记录筛选和隐藏的轨道"
        } else if tab.live.is_live && tab.live.following {
            "正在跟随直播 · 选择一帧即可固定查看位置"
        } else if tab.live.is_live {
            "正在查看历史位置 · 回到实时可跟随最新可见帧"
        } else if tab.session.frames.is_empty() && store.active_live_status().is_some() {
            "未采集到媒体帧 · 可从来源菜单重新连接"
        } else if tab.session.frames.is_empty() {
            "拖入媒体文件或抓包文件"
        } else {
            ""
        };

        let context = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .overflow_hidden()
            .gap(px(6.))
            .when(
                status.is_none() && hint.is_empty() && width >= px(560.),
                |el| {
                    let shortcut =
                        |id: &'static str,
                         key: &'static str,
                         label: &'static str,
                         action: Box<dyn gpui::Action>| {
                            tool(id)
                                .px(px(3.))
                                .accessibility_label(label)
                                .child(keycap(key))
                                .child(label)
                                .on_click(move |_, w, cx| {
                                    w.dispatch_action(action.boxed_clone(), cx)
                                })
                        };
                    el.child(shortcut(
                        "status-region",
                        "F6",
                        "切换区域",
                        Box::new(crate::actions::NextRegion),
                    ))
                    .when(store.single_keys && width >= px(820.), |el| {
                        el.child(shortcut(
                            "status-prev",
                            "[",
                            "上一帧",
                            Box::new(crate::actions::PrevFrame),
                        ))
                        .child(shortcut(
                            "status-next",
                            "]",
                            "下一帧",
                            Box::new(crate::actions::NextFrame),
                        ))
                    })
                    .when(width >= px(710.), |el| {
                        el.child(shortcut(
                            "status-command",
                            if store.single_keys { "/" } else { "⌘K" },
                            "命令",
                            Box::new(crate::actions::OpenCommandPalette),
                        ))
                    })
                    .when(store.single_keys && width >= px(1050.), |el| {
                        el.child(shortcut(
                            "status-help",
                            "?",
                            "快捷键",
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
                        "前一 PTS"
                    } else {
                        "已对齐"
                    };
                    let sign = if delta > 0 { "+" } else { "" };
                    Some(format!(
                        "{relation} · {sign}{} · 来源 #{}",
                        analyzer_app::format_micros(delta),
                        id.0
                    ))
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
                        .child("所选帧被筛选隐藏"),
                )
            })
            .when_some(tab.frame_range(), |el, (first, last)| {
                el.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(colors::config())
                        .child(format!("范围 #{first}–#{last}")),
                )
            })
            .when_some(status, |el, (message, is_error)| {
                let services = self.services.clone();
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
                            .label("重新保存…")
                            .tooltip("为同一快照与范围重新选择路径")
                            .on_click(move |_, _, cx| {
                                engine.update(cx, |store, cx| store.retry_save(sid, cx));
                            }),
                    )
                })
                .child(
                    icon_button("dismiss-status", IconName::X, "关闭通知").on_click(
                        move |_, window, cx| {
                            services.dispatch(AppCommand::ClearStatus, Some(window), cx);
                        },
                    ),
                )
            });
        status_strip().child(context).child(self.system.clone())
    }
}
