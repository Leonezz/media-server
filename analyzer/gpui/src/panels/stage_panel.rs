use analyzer_app::{
    AppCommand, SessionState, StageDataKind, SyncLink, SyncMode, project_reference_graph,
};
use analyzer_decode::DecodeState;
use gpui::{
    Anchor, App, Context, EventEmitter, FocusHandle, Focusable, IntoElement, ObjectFit,
    ParentElement, Render, Styled, StyledImage as _, Subscription, Window, assets::IconName, div,
    img, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    ElementExt as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    menu::{DropdownMenu as _, PopupMenuItem},
};

use crate::{
    components::StatusBadge,
    presenters::{PresenterRegistry, StageRenderContext},
    stores::{AppServices, EngineStore},
    theme::colors,
};

pub struct StagePanel {
    services: AppServices,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for StagePanel {}

impl Focusable for StagePanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for StagePanel {
    fn panel_name(&self) -> &'static str {
        "yams.stage"
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }
}

impl DockPanel for StagePanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "ZONE 3 · STAGE & PROBE"
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl StagePanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let video_source = |tab: &analyzer_app::SessionState| {
            let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
                return None;
            };
            tab.session.frame(frame_id).map(|f| (tab.id, f.track_id))
        };
        let mut source = video_source(services.engine.read(cx).active_tab());
        let sub_engine = cx.observe(&services.engine, move |this, store, cx| {
            // Keep a probe across frame steps, never across video tracks or tabs.
            let tab = store.read(cx).active_tab();
            let active = video_source(tab);
            if source != active {
                source = active;
                this.services
                    .viewport
                    .update(cx, |vp, _| vp.video = Default::default());
            } else if let Some(view) = this.services.viewport.read(cx).video.reference_graph
                && let StageDataKind::Video { frame_id, .. } = tab.stage_data
            {
                // Commit each selection transition, even if no graph is rendered
                // between two rapid jumps back to the same picture.
                let next = (view.source == tab.session.source_id).then(|| {
                    let slice = project_reference_graph(
                        &tab.session,
                        frame_id,
                        &tab.selection.lineage_stack,
                    )
                    .and_then(|graph| graph.slice().map(|s| s.sub_unit_id));
                    view.follow(frame_id, slice)
                });
                if next != Some(view) {
                    this.services
                        .viewport
                        .update(cx, |vp, _| vp.video.reference_graph = next);
                }
            }
            cx.notify();
        });
        let sub_vp = cx.observe(&services.viewport, |_, _, cx| cx.notify());
        let sub_audio = cx.observe(&services.audio_context, |_, _, cx| cx.notify());
        Self {
            services,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub_engine, sub_vp, sub_audio],
        }
    }
}

fn sync_picker(services: AppServices, selected: SyncMode) -> impl IntoElement {
    const OPTIONS: [(SyncMode, &str, &str); 5] = [
        (SyncMode::Pts, "PTS", "Presentation time (PTS)"),
        (SyncMode::Dts, "DTS", "Decode time (DTS)"),
        (SyncMode::FrameIndex, "Frame #", "Frame index"),
        (SyncMode::ArrivalUs, "Arrival", "Packet arrival time"),
        (SyncMode::Off, "Independent", "Independent selections"),
    ];
    let (_, label, _) = OPTIONS.iter().find(|(mode, ..)| *mode == selected).unwrap();
    Button::new("comparison-sync")
        .label(if selected == SyncMode::Off {
            label.to_string()
        } else {
            format!("Sync by {label}")
        })
        .dropdown_caret(true)
        .xsmall()
        .outline()
        .tooltip("Match B to the nearest frame in A by time or frame number")
        .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
            for (mode, _, name) in OPTIONS {
                let svc = services.clone();
                menu = menu.item(PopupMenuItem::new(name).checked(mode == selected).on_click(
                    move |_, window, cx| {
                        svc.dispatch(
                            AppCommand::SetSyncLink(SyncLink {
                                mode,
                                locked: mode != SyncMode::Off,
                            }),
                            Some(window),
                            cx,
                        );
                    },
                ));
            }
            menu
        })
}

fn comparison_side(store: &EngineStore, tab: &SessionState, unmatched: bool) -> impl IntoElement {
    let primary = tab.id == store.engine.active_tab;
    let frame = tab
        .selection
        .selected_frame
        .filter(|_| !unmatched)
        .and_then(|id| tab.session.frame(id));
    let mut details = String::new();
    let mut timing = String::new();
    let mut warning = false;
    let mut image = None;
    let message = if let Some(frame) = frame {
        details = format!(
            "#{}  {} · {}",
            frame.index,
            frame.kind.short_badge(),
            frame.codec.short_name()
        );
        timing = format!(
            "PTS {} · DTS {} ms  ·  {} B",
            frame.pts_ms,
            frame.dts_ms,
            tab.session.frame_byte_len(frame.id)
        );
        warning = frame.is_corrupted || frame.is_error_propagated;
        if matches!(tab.stage_data, StageDataKind::Video { .. }) {
            match store.comparison_picture(tab) {
                Some((_, DecodeState::Undecodable { missing_prereq, .. }, _)) => {
                    warning = true;
                    missing_prereq.clone()
                }
                Some((channel, state, picture)) => {
                    warning |= matches!(state, DecodeState::CorruptedBestEffort { .. });
                    details.push_str(" · ");
                    details.push_str(channel.label());
                    image = picture;
                    "Picture unavailable".to_owned()
                }
                None => "Decoding…".to_owned(),
            }
        } else {
            frame.summary.clone()
        }
    } else if unmatched {
        "No matching frame. Try frame index or independent selections.".to_owned()
    } else {
        "Select a frame to compare".to_owned()
    };
    let badge = if primary {
        StatusBadge::new("A · Active").accent()
    } else {
        StatusBadge::new("B · Reference").config()
    };
    let canvas = div()
        .relative()
        .w_full()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center()
        .bg(colors::bg_canvas());
    let canvas = if let Some(image) = image {
        canvas.child(
            img(image)
                .object_fit(ObjectFit::Contain)
                .absolute()
                .size_full(),
        )
    } else {
        canvas.child(
            div()
                .p_3()
                .text_color(colors::text_secondary())
                .child(message),
        )
    };

    div()
        .flex_1()
        .min_w_0()
        .h_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .text_xs()
        .when(!primary, |el| {
            el.border_l_1().border_color(colors::border())
        })
        .child(
            div()
                .flex_none()
                .h(px(28.))
                .px_2()
                .flex()
                .items_center()
                .gap_1()
                .bg(colors::bg_surface())
                .child(badge)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(colors::text_primary())
                        .child(tab.title.clone()),
                ),
        )
        .child(
            div()
                .flex_none()
                .px_2()
                .py_1()
                .truncate()
                .text_color(if warning {
                    colors::warn_amber()
                } else {
                    colors::text_secondary()
                })
                .child(if warning {
                    format!("Damaged · {details}")
                } else {
                    details
                }),
        )
        .child(canvas)
        .child(
            div()
                .flex_none()
                .px_2()
                .py_1()
                .truncate()
                .text_color(colors::text_secondary())
                .child(timing),
        )
}

fn comparison(
    services: &AppServices,
    store: &EngineStore,
    secondary: &SessionState,
) -> impl IntoElement {
    let engine = &store.engine;
    let mode = if engine.sync_link.locked {
        engine.sync_link.mode
    } else {
        SyncMode::Off
    };
    let matched = engine
        .comparison_match()
        .filter(|m| secondary.selection.anchor == m.anchor);
    let unmatched = mode != SyncMode::Off && matched.is_none();
    let status = match (mode, matched) {
        (SyncMode::Off, _) => "Swap to edit B".to_owned(),
        (_, None) => "No match".to_owned(),
        (mode, Some(m)) => {
            let units = match mode {
                SyncMode::ArrivalUs => "µs",
                SyncMode::FrameIndex => "frames",
                _ => "ms",
            };
            format!("B − A  {:+} {units}", m.delta)
        }
    };
    let swap = services.clone();
    let close = services.clone();
    let id = secondary.id;
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(colors::bg_panel())
        .child(
            div()
                .h(px(34.))
                .flex_none()
                .px_2()
                .flex()
                .items_center()
                .gap_2()
                .child(sync_picker(services.clone(), mode))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(if unmatched {
                            colors::warn_amber()
                        } else {
                            colors::text_secondary()
                        })
                        .child(status),
                )
                .child(
                    Button::new("swap-comparison")
                        .label("Swap A/B")
                        .xsmall()
                        .ghost()
                        .tooltip("Make B the active session in the timeline and inspector")
                        .on_click(move |_, window, cx| {
                            swap.dispatch(AppCommand::SwitchTab(id), Some(window), cx)
                        }),
                )
                .child(
                    Button::new("close-comparison")
                        .icon(IconName::X)
                        .xsmall()
                        .ghost()
                        .tooltip("Stop comparing and restore the stage")
                        .on_click(move |_, window, cx| {
                            close.dispatch(AppCommand::SetSecondaryTab(None), Some(window), cx)
                        }),
                ),
        )
        .child(
            div()
                .flex()
                .w_full()
                .flex_1()
                .min_h_0()
                .child(comparison_side(store, store.active_tab(), false))
                .child(comparison_side(store, secondary, unmatched)),
        )
}

impl Render for StagePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        if let Some(secondary) = store.engine.secondary_tab() {
            return comparison(&self.services, store, secondary).into_any_element();
        }
        let stage = store.active_tab().stage_data.clone();
        let (presenter, contributors) = {
            let reg = cx.global::<PresenterRegistry>();
            (reg.stage_for(&stage), reg.stage_contributors())
        };

        let ctx = StageRenderContext {
            services: &self.services,
            stage: &stage,
        };
        let mut contributions = Vec::new();
        for contrib in contributors {
            contributions.extend(contrib.contribute(&ctx, window, cx));
        }

        let content = match presenter {
            Some(p) => p.render(&ctx, contributions, window, cx),
            None => {
                let hint = match &stage {
                    StageDataKind::Empty { hint } => *hint,
                    _ => "No stage presenter registered for item",
                };
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(colors::text_muted())
                    .child(hint)
                    .into_any_element()
            }
        };

        let compact = self.services.viewport.read(cx).compact_overlay.clone();
        div()
            .size_full()
            .min_w(px(280.))
            .bg(colors::bg_canvas())
            .child(content)
            .on_prepaint(move |bounds, window, _| {
                let width = bounds.size.width;
                let next = width > px(0.) && width < px(580.);
                if compact.replace(next) != next {
                    window.request_animation_frame();
                }
            })
            .into_any_element()
    }
}
