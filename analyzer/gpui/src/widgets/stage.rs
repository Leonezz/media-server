use super::preview::{self, PreviewRole};
use analyzer_app::{AppCommand, SessionState, StageDataKind, SyncLink, SyncMode};
use gpui::{
    Anchor, App, Context, FocusHandle, Focusable, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, assets::IconName, div, prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    ElementExt as _,
    menu::{DropdownMenu as _, PopupMenuItem},
};
use rust_i18n::t;

use crate::{
    components::{action, icon_button, readout, tool},
    design::{self, colors, metrics},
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
                && let StageDataKind::Video { .. } = tab.stage_data
            {
                // Commit each selection transition, even if no graph is rendered
                // between two rapid jumps back to the same picture.
                let next = store
                    .read(cx)
                    .reference_window(Some(view))
                    .map(|scene| scene.view);
                if next != Some(view) {
                    this.services
                        .viewport
                        .update(cx, |vp, _| vp.video.reference_graph = next);
                }
            }
            let video = this.services.viewport.read(cx).video;
            store.update(cx, |engine, cx| {
                engine.sync_prediction(video.locked, cx);
                engine.sync_region(video.locked, video.region_component, video.region_depth, cx)
            });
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
            let video = viewport.read(cx).video;
            this.services.engine.update(cx, |store, cx| {
                store.sync_prediction(locked, cx);
                store.sync_region(locked, video.region_component, video.region_depth, cx);
            });
            cx.notify();
        });
        let previews = cx.observe(&services.previews, |_, _, cx| cx.notify());
        let sub_audio = cx.observe(&services.audio_context, |_, _, cx| cx.notify());
        let sub_video = cx.observe(&services.video_preview, |_, _, cx| cx.notify());
        Self {
            services,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub_engine, sub_vp, sub_audio, sub_video, previews],
        }
    }
}

fn sync_picker(services: AppServices, selected: SyncMode) -> impl IntoElement {
    let options = [
        (SyncMode::Pts, "PTS".into(), t!("compare_pts")),
        (SyncMode::Dts, "DTS".into(), t!("compare_dts")),
        (
            SyncMode::FrameIndex,
            t!("records_number"),
            t!("stage_record_number"),
        ),
        (
            SyncMode::ArrivalUs,
            t!("timing_arrival"),
            t!("compare_arrival"),
        ),
        (
            SyncMode::Off,
            t!("help_independent"),
            t!("compare_independent"),
        ),
    ];
    let (_, label, _) = options.iter().find(|(mode, ..)| *mode == selected).unwrap();
    action("comparison-sync")
        .label(if selected == SyncMode::Off {
            label.to_string()
        } else {
            t!("compare_aligned", axis = label).into_owned()
        })
        .dropdown_caret(true)
        .outline()
        .accessibility_label(t!("compare_mode", mode = label).into_owned())
        .tooltip(t!("compare_help"))
        .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, cx| {
            let engine = &services.engine.read(cx).engine;
            for (mode, _, name) in options.iter().cloned() {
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
        (SyncMode::Off, _) => t!("compare_swap_hint").into_owned(),
        (_, None) => t!("compare_no_match").into_owned(),
        (mode, Some(m)) => match mode {
            SyncMode::FrameIndex => t!("compare_delta", delta = m.delta : {:+}).into_owned(),
            SyncMode::ArrivalUs => format!("B − A  {:+} µs", m.delta),
            _ if m.delta % 1000 == 0 => format!("B − A  {:+} ms", m.delta / 1000),
            _ => format!("B − A  {:+} µs", m.delta),
        },
    };
    let swap = services.clone();
    let close = services.clone();
    let id = secondary.id;
    let stage_size = services.viewport.read(cx).stage_size.get();
    let scale = design::current().text_size.factor();
    let stacked = stage_size.width < px(560. * scale);
    let status = || {
        readout("comparison-status", status.clone())
            .min_w_0()
            .truncate()
            .text_size(metrics().small)
            .text_color(if unmatched {
                colors::warning()
            } else {
                colors::text_secondary()
            })
            .child(status.clone())
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .bg(colors::bg_panel())
        .child(
            div()
                .min_h(metrics().toolbar)
                .flex_none()
                .px_1()
                .flex()
                .items_center()
                .gap_1()
                .child(sync_picker(services.clone(), mode))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .when(!stacked, |el| el.pl_2().child(status())),
                )
                .child(
                    tool("swap-comparison")
                        .label(if stacked {
                            t!("compare_swap")
                        } else {
                            t!("compare_swap_ab")
                        })
                        .accessibility_label(t!("compare_sources"))
                        .tooltip(t!("compare_inspect"))
                        .on_click(move |_, window, cx| {
                            swap.dispatch(AppCommand::SwapComparison(id), Some(window), cx)
                        }),
                )
                .child(
                    icon_button("close-comparison", IconName::X, t!("top_end_compare")).on_click(
                        move |_, window, cx| {
                            close.dispatch(AppCommand::SetSecondaryTab(None), Some(window), cx)
                        },
                    ),
                ),
        )
        .when(stacked, |el| {
            el.child(status().flex_none().w_full().px_2().pb_1())
        })
        .child(
            div()
                .flex()
                .w_full()
                .flex_1()
                .min_h_0()
                .when(stacked, |el| el.flex_col())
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
                    PreviewRole::Secondary { unmatched, stacked },
                    cx,
                )),
        )
}

impl MediaStage {
    fn stage_content(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        if let Some(step) = self.services.video_preview.read(cx).shown() {
            return crate::views::video::playing(&self.services, step, cx);
        }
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

        match presenter {
            Some(p) => p.render(&ctx, contributions, window, cx),
            None => {
                let hint = match &stage {
                    StageDataKind::Empty { hint } => hint.clone(),
                    _ => t!("compare_unavailable"),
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
        }
    }
}

impl Render for MediaStage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stage_size = self.services.viewport.read(cx).stage_size.clone();
        let content = self.stage_content(window, cx);
        div()
            .size_full()
            .min_w_0()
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
