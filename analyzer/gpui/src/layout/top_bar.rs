use crate::{
    components::{
        divider, icon_button, primary, toggle, tool, toolbar_icon,
        workspace::{command_button, masthead, source_button},
    },
    design::{colors, layout::Workspace},
    stores::AppServices,
};
use analyzer_app::{
    AnalysisView, AppCommand, SessionId, StageDataKind, SyncLink, SyncMode, VideoComparison,
};
use analyzer_core::InputFormat;
use gpui::{
    Anchor, Context, EventEmitter, IntoElement, ParentElement as _, Pixels, Render, Styled as _,
    Subscription, Window, assets::IconName, div, prelude::FluentBuilder as _, px,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use rust_i18n::t;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopBarEvent {
    ToggleLiveBar,
    OpenCommandPalette,
    Guide,
    Keyboard,
    ShowProblems(SessionId),
}

pub struct TopBar {
    services: AppServices,
    pub(super) guide_open: bool,
    _subscription: Subscription,
}
impl EventEmitter<TopBarEvent> for TopBar {}

impl TopBar {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            guide_open: false,
            _subscription: subscription,
        }
    }

    fn sources(&self, width: Pixels, cx: &Context<Self>) -> impl IntoElement + use<> {
        let owner = cx.weak_entity();
        let services = self.services.clone();
        let current = services.engine.read(cx).active_tab();
        let title = if services.engine.read(cx).engine.secondary_tab.is_some() {
            format!("A  ·  {}", current.title)
        } else {
            current.title.clone()
        };
        source_button(title, current.live.is_live, width).dropdown_menu_with_anchor(
            Anchor::TopLeft,
            move |menu, _, cx| {
                let engine = &services.engine.read(cx).engine;
                let open = services.clone();
                let live = owner.clone();
                let mut menu = menu
                    .scrollable(true)
                    .item(
                        PopupMenuItem::new(t!("top_open"))
                            .icon(IconName::FolderOpen)
                            .on_click(move |_, w, cx| {
                                open.dispatch(AppCommand::RequestOpenFileDialog, Some(w), cx)
                            }),
                    )
                    .item(
                        PopupMenuItem::new(if engine.live_bar_open {
                            t!("top_hide_live")
                        } else {
                            t!("top_live")
                        })
                        .icon(IconName::Radio)
                        .on_click(move |_, _, cx| {
                            let _ = live.update(cx, |_, cx| cx.emit(TopBarEvent::ToggleLiveBar));
                        }),
                    )
                    .separator()
                    .label(t!("top_sources"));
                for tab in &engine.tabs {
                    let id = tab.id;
                    let svc = services.clone();
                    let role = if engine.secondary_tab == Some(id) {
                        "B · "
                    } else {
                        ""
                    };
                    menu = menu.item(
                        PopupMenuItem::new(format!(
                            "{role}{}    {}",
                            tab.title,
                            format_badge(tab.session.format)
                        ))
                        .checked(engine.active_tab == id)
                        .on_click(move |_, w, cx| {
                            svc.dispatch(AppCommand::SwitchTab(id), Some(w), cx)
                        }),
                    );
                }
                let active = engine.active_tab();
                let id = active.id;
                let problems = owner.clone();
                let close = services.clone();
                let actionable = active.session.summary.actionable_count();
                let infos = active.session.summary.info_count;
                let item_label = if actionable == 0 && infos > 0 {
                    t!("top_notes", count = infos).into_owned()
                } else if actionable > 0 && infos > 0 {
                    t!("top_issues_with_notes", count = actionable, notes = infos).into_owned()
                } else if actionable > 0 {
                    t!("top_issues", count = actionable).into_owned()
                } else {
                    t!("top_diagnostics_zero").into_owned()
                };
                menu.separator()
                    .item(
                        PopupMenuItem::new(item_label)
                            .icon(IconName::ListChecks)
                            .on_click(move |_, _, cx| {
                                let _ = problems
                                    .update(cx, |_, cx| cx.emit(TopBarEvent::ShowProblems(id)));
                            }),
                    )
                    .item(
                        PopupMenuItem::new(t!("top_close"))
                            .icon(IconName::X)
                            .on_click(move |_, w, cx| {
                                close.dispatch(AppCommand::CloseTab(id), Some(w), cx)
                            }),
                    )
            },
        )
    }
}

fn export_picker(services: AppServices, compact: bool) -> impl IntoElement {
    toolbar_icon(
        primary("top-export-menu"),
        IconName::Download,
        t!("top_export"),
        compact,
    )
    .tooltip(t!("top_export_hint"))
    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
        let slice = services.clone();
        let report = services.clone();
        let available = super::export_dialog::available(services.engine.read(cx).active_tab());
        menu.item(
            PopupMenuItem::new(if available {
                t!("action_export")
            } else {
                t!("top_empty")
            })
            .icon(IconName::Scissors)
            .disabled(!available)
            .on_click(move |_, w, cx| slice.dispatch(AppCommand::RequestExportSlice, Some(w), cx)),
        )
        .separator()
        .item(
            PopupMenuItem::new(t!("top_report"))
                .icon(IconName::FileText)
                .on_click(move |_, w, cx| {
                    report.dispatch(AppCommand::RequestExportReport, Some(w), cx)
                }),
        )
    })
}

fn position_list(services: AppServices, count: usize) -> impl IntoElement {
    icon_button(
        "position-list",
        IconName::List,
        t!("top_marks", count = count).into_owned(),
    )
    .when(count > 0, |b| {
        b.w_auto().px(px(4.)).label(count.to_string())
    })
    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
        let tab = services.engine.read(cx).active_tab();
        let session = tab.id;
        let current = tab.current_position();
        let mut menu = menu.scrollable(true).label(t!("top_source_marks"));
        if tab.position_count() == 0 {
            return menu.label(t!("top_mark_hint"));
        }
        for mark in tab.position_marks() {
            let view = mark.view.label();
            let label = super::status_bar::anchor_label(mark.anchor);
            let location = mark
                .field
                .as_ref()
                .map(|field| {
                    let name = field.path.rsplit('.').next().unwrap_or(&field.path);
                    match field.byte {
                        Some(byte) => {
                            t!("top_offset", field = name, offset = byte : {:X}).into_owned()
                        }
                        None => format!(" · {name}"),
                    }
                })
                .unwrap_or_default();
            let svc = services.clone();
            let entry = mark.clone();
            menu = menu.item(
                PopupMenuItem::new(format!("{view}    {label}{location}"))
                    .checked(mark == &current)
                    .on_click(move |_, w, cx| {
                        svc.dispatch(
                            AppCommand::RecallPositionMark {
                                session,
                                position: Box::new(entry.clone()),
                            },
                            Some(w),
                            cx,
                        )
                    }),
            );
        }
        let svc = services.clone();
        menu.separator().item(
            PopupMenuItem::new(t!("action_next_mark"))
                .icon(IconName::ChevronRight)
                .on_click(move |_, w, cx| svc.dispatch(AppCommand::NextPositionMark, Some(w), cx)),
        )
    })
}

fn comparison_picker(services: AppServices, comparing: bool, compact: bool) -> impl IntoElement {
    let label = if comparing {
        t!("top_comparing")
    } else {
        t!("top_pair")
    };
    let picker = toolbar_icon(tool("compare-picker"), IconName::Columns2, label, compact);
    toggle(picker, comparing)
        .accessibility_label(t!("top_compare"))
        .tooltip(t!("top_compare_hint"))
        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
            let engine = &services.engine.read(cx).engine;
            let tab = engine.active_tab();
            let pin = services.clone();
            let (label, comparison, enabled) =
                if let Some(VideoComparison::Pinned(id)) = tab.video_focus.comparison {
                    (t!("top_unpin", frame = id.0).into_owned(), None, true)
                } else if let StageDataKind::Video { frame_id, .. } = tab.stage_data {
                    (
                        t!("top_pin", frame = frame_id.0).into_owned(),
                        Some(VideoComparison::Pinned(frame_id)),
                        true,
                    )
                } else {
                    (t!("top_pin_hint").into(), None, false)
                };
            let mut menu = menu
                .scrollable(true)
                .label(t!("top_same_source"))
                .item(
                    PopupMenuItem::new(label)
                        .icon(IconName::Pin)
                        .disabled(!enabled || engine.secondary_tab.is_some())
                        .on_click(move |_, w, cx| {
                            pin.dispatch(
                                AppCommand::SetAnalysisView(AnalysisView::Video),
                                Some(w),
                                cx,
                            );
                            pin.dispatch(AppCommand::SetVideoComparison(comparison), Some(w), cx);
                        }),
                )
                .separator()
                .label(t!("top_reference"));
            if engine.tabs.len() < 2 {
                let open = services.clone();
                menu = menu.item(
                    PopupMenuItem::new(t!("top_another"))
                        .icon(IconName::FolderOpen)
                        .on_click(move |_, w, cx| {
                            open.dispatch(AppCommand::RequestOpenFileDialog, Some(w), cx)
                        }),
                );
            }
            for (i, tab) in engine.tabs.iter().enumerate() {
                let id = tab.id;
                if id == engine.active_tab {
                    continue;
                }
                let svc = services.clone();
                menu = menu.item(
                    PopupMenuItem::new(format!("{}  {}", i + 1, tab.title))
                        .checked(engine.secondary_tab == Some(id))
                        .on_click(move |_, window, cx| {
                            let store = svc.engine.read(cx);
                            let start = store.engine.secondary_tab.is_none()
                                || !store.engine.can_sync(id, store.engine.sync_link.mode);
                            let mode = [
                                SyncMode::Pts,
                                SyncMode::ArrivalUs,
                                SyncMode::FrameIndex,
                                SyncMode::Off,
                            ]
                            .into_iter()
                            .find(|&mode| store.engine.can_sync(id, mode))
                            .unwrap_or(SyncMode::Off);
                            let view = store.active_tab().comparison_view();
                            svc.dispatch(AppCommand::SetAnalysisView(view), Some(window), cx);
                            svc.dispatch(AppCommand::SetSecondaryTab(Some(id)), Some(window), cx);
                            if start {
                                svc.dispatch(
                                    AppCommand::SetSyncLink(SyncLink {
                                        mode,
                                        locked: mode != SyncMode::Off,
                                    }),
                                    Some(window),
                                    cx,
                                );
                            }
                        }),
                );
            }
            if engine.secondary_tab.is_some() {
                let svc = services.clone();
                menu = menu
                    .separator()
                    .item(PopupMenuItem::new(t!("top_end_compare")).on_click(
                        move |_, window, cx| {
                            svc.dispatch(AppCommand::SetSecondaryTab(None), Some(window), cx);
                        },
                    ));
            }
            menu
        })
}

fn format_badge(format: InputFormat) -> &'static str {
    match format {
        InputFormat::Flv => "FLV",
        InputFormat::Mp4 => "MP4 / fMP4",
        InputFormat::AnnexBH264 => "H264",
        InputFormat::AnnexBHevc => "HEVC",
        InputFormat::Ivf => "IVF",
        InputFormat::Av1Obu => "AV1",
        InputFormat::AacAdts => "ADTS",
        InputFormat::Pcap => "PCAP",
        InputFormat::PcapNg => "PCAPNG",
        InputFormat::Rtsp => "RTSP",
        InputFormat::Sdp => "SDP",
        InputFormat::Unknown => "RAW",
    }
}

impl Render for TopBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = window.viewport_size().width;
        let layout = Workspace::current(width);
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let marked = tab.position_marked();
        let count = tab.position_count();
        let mark = self.services.clone();
        let comparing = store.engine.secondary_tab.is_some()
            || matches!(tab.video_focus.comparison, Some(VideoComparison::Pinned(_)));
        let actions = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(if layout.narrow { 1. } else { 4. }))
            .text_color(colors::text_secondary())
            .child(
                toggle(
                    icon_button(
                        "mark-position",
                        if marked {
                            IconName::BookmarkCheck
                        } else {
                            IconName::Bookmark
                        },
                        if marked {
                            t!("top_remove_mark")
                        } else {
                            t!("top_bookmark")
                        },
                    ),
                    marked,
                )
                .when(!layout.compact, |b| {
                    b.w_auto().px(px(6.)).label(t!("top_marks_short"))
                })
                .on_click(move |_, w, cx| {
                    mark.dispatch(AppCommand::TogglePositionMark, Some(w), cx)
                }),
            )
            .child(position_list(self.services.clone(), count))
            .when(!layout.narrow, |el| el.child(divider()))
            .child(
                toggle(
                    icon_button("guide", IconName::BookOpen, t!("top_guide")),
                    self.guide_open,
                )
                .on_click(cx.listener(|_, _, _, cx| cx.emit(TopBarEvent::Guide))),
            )
            .child(
                icon_button("keyboard", IconName::Keyboard, t!("action_shortcuts"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(TopBarEvent::Keyboard))),
            )
            .when(!layout.narrow, |el| el.child(divider()))
            .child(comparison_picker(
                self.services.clone(),
                comparing,
                layout.compact,
            ))
            .child(export_picker(self.services.clone(), layout.narrow));
        masthead(
            width,
            self.sources((width * 0.22).min(px(315.)), cx),
            command_button(layout)
                .on_click(cx.listener(|_, _, _, cx| cx.emit(TopBarEvent::OpenCommandPalette))),
            actions,
        )
    }
}
