use super::preview::{self, PreviewRole};
use analyzer_app::{
    AppCommand, SessionState, StageDataKind, SyncLink, SyncMode, project_reference_graph,
};
use gpui::{
    Anchor, App, Context, FocusHandle, Focusable, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, assets::IconName, div, px,
};
use gpui_kit::component::{
    ElementExt as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
};

use crate::{
    design::colors,
    presenters::{PresenterRegistry, StageRenderContext},
    stores::{AppServices, EngineStore},
};

pub struct MediaStage {
    services: AppServices,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for MediaStage {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MediaStage {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let video_source = |tab: &analyzer_app::SessionState| {
            let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
                return None;
            };
            tab.session.frame(frame_id).map(|f| (tab.id, f.track_id))
        };
        let mut source = video_source(services.engine.read(cx).active_tab());
        let mut viewports = std::collections::HashMap::new();
        let sub_engine = cx.observe(&services.engine, move |this, store, cx| {
            let engine = &store.read(cx).engine;
            let Some(tab) = engine.try_active_tab() else {
                return;
            };
            let active = video_source(tab);
            let probe = tab.video_focus.probe;
            if source != active || this.services.viewport.read(cx).video.locked != probe {
                let mut next = this.services.viewport.read(cx).video;
                if source != active {
                    if let Some(key) = source {
                        viewports.insert(key, next.parked());
                    }
                    viewports.retain(|(id, _), _| engine.tab_by_id(*id).is_some());
                    next = active
                        .and_then(|key| viewports.remove(&key))
                        .unwrap_or_default();
                    source = active;
                }
                next.locked = probe;
                this.services.viewport.update(cx, |vp, _| vp.video = next);
            }
            let tab = store.read(cx).active_tab();
            if let Some(view) = this.services.viewport.read(cx).video.reference_graph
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
        let sub_vp = cx.observe(&services.viewport, |this, viewport, cx| {
            let locked = viewport.read(cx).video.locked;
            let Some(tab) = this.services.engine.read(cx).engine.try_active_tab() else {
                return;
            };
            if matches!(tab.stage_data, StageDataKind::Video { .. })
                && tab.video_focus.probe != locked
            {
                this.services.engine.update(cx, |store, cx| {
                    store.engine.active_tab_mut().video_focus.probe = locked;
                    cx.notify();
                });
            }
            cx.notify();
        });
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
        .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, cx| {
            let engine = &services.engine.read(cx).engine;
            for (mode, _, name) in OPTIONS {
                if !engine
                    .secondary_tab
                    .is_some_and(|id| engine.can_sync(id, mode))
                {
                    continue;
                }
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

fn comparison(
    services: &AppServices,
    store: &EngineStore,
    secondary: &SessionState,
    cx: &App,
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
        (mode, Some(m)) => match mode {
            SyncMode::FrameIndex => format!("B − A  {:+} records", m.delta),
            SyncMode::ArrivalUs => format!("B − A  {:+} µs", m.delta),
            _ if m.delta % 1000 == 0 => format!("B − A  {:+} ms", m.delta / 1000),
            _ => format!("B − A  {:+} µs", m.delta),
        },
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
                            colors::warning()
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
                            swap.dispatch(AppCommand::SwapComparison(id), Some(window), cx)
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
                .child(preview::render(
                    services,
                    store,
                    store.active_tab(),
                    PreviewRole::Primary,
                    cx,
                ))
                .child(preview::render(
                    services,
                    store,
                    secondary,
                    PreviewRole::Secondary { unmatched },
                    cx,
                )),
        )
}

impl Render for MediaStage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        if matches!(
            store.active_tab().analysis_view,
            analyzer_app::AnalysisView::Video
                | analyzer_app::AnalysisView::Timing
                | analyzer_app::AnalysisView::Audio
        ) && let Some(secondary) = store.engine.secondary_tab()
        {
            return comparison(&self.services, store, secondary, cx).into_any_element();
        }
        if store.active_tab().analysis_view == analyzer_app::AnalysisView::Timing
            && matches!(
                store.active_tab().stage_data,
                StageDataKind::Video { .. } | StageDataKind::Audio { .. }
            )
        {
            return preview::render(
                &self.services,
                store,
                store.active_tab(),
                PreviewRole::Timing,
                cx,
            )
            .into_any_element();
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

        let stage_size = self.services.viewport.read(cx).stage_size.clone();
        div()
            .size_full()
            .min_w(px(280.))
            .bg(colors::bg_canvas())
            .child(content)
            .on_prepaint(move |bounds, window, _| {
                if stage_size.replace(bounds.size) != bounds.size {
                    window.request_animation_frame();
                }
            })
            .into_any_element()
    }
}
