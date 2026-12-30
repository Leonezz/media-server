mod block_detail;
mod blocks;
mod coordinates;
mod dependencies;
mod filters;
pub(crate) mod inspector;
mod matrix;
mod paired;
mod picture;
mod probe;
use std::borrow::Cow;

use picture::{render_image_frame, render_viewport_content, update_video};
use probe::render_probe_and_histogram;
use rust_i18n::t;
mod prediction;
mod reconstruction;
mod references;
mod regions;
mod scan_lane;

use analyzer_app::AppCommand;
use analyzer_app::{StageDataKind, VideoMetaSummary};
use analyzer_core::EntityAnchor;
use analyzer_decode::{ChannelView, DecodeState};
use analyzer_playback::{DecodedVideoFrame, PlaneLayout};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, Entity, InteractiveElement, IntoElement,
    MouseButton, ParentElement, PinchEvent, StatefulInteractiveElement as _, Styled,
    StyledImage as _, Window, assets::IconName, canvas, div, outline, prelude::FluentBuilder, px,
    rgb, size,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    popover::Popover,
    tooltip::Tooltip,
};

use crate::{
    actions::{ResetZoom, ToggleHistogram, ZoomIn, ZoomOut},
    components::slots::stage_shell::StageSlotLocation,
    components::slots::{StageShell, StageSlotContribution},
    components::{StatusBadge, toggle, tool},
    design::colors,
    presenters::contributor::StageContributor,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::{entity_issues, render_entity_diagnostics, render_presentation},
    },
    stores::{AppServices, ViewportStore, viewport::VideoViewport},
};

/// An indexed presentation remains navigable without a preview decoder.
pub struct PictureFlowContributor;

impl StageContributor for PictureFlowContributor {
    fn id(&self) -> &'static str {
        "video.presentation"
    }

    fn contribute(
        &self,
        ctx: &StageRenderContext<'_>,
        _: &mut Window,
        cx: &mut App,
    ) -> Vec<StageSlotContribution> {
        let StageDataKind::Video { frame_id, .. } = ctx.stage else {
            return Vec::new();
        };
        let store = ctx.services.engine.read(cx);
        let tab = store.active_tab();
        if tab.selection.selected_frame != Some(*frame_id) {
            return Vec::new();
        }
        let Some(panel) = analyzer_app::project_presentation(&tab.session, *frame_id) else {
            return Vec::new();
        };
        let services = ctx.services.clone();
        let selected = tab.selection.analysis.and_then(|key| panel.row_for(key));
        let trigger = tool("video-presentation-button")
            .label(t!(panel.title).into_owned())
            .when_some(selected.or_else(|| panel.rows.first()), |button, row| {
                button.tooltip(row.note.clone())
            });
        let menu = Popover::new(("video-presentation", frame_id.0 as usize))
            .anchor(gpui::Anchor::TopLeft)
            .trigger(trigger.dropdown_caret(true))
            .content(move |_, window, cx| {
                div()
                    .w((window.viewport_size().width - px(64.)).min(px(590.)))
                    .children(render_presentation(&services, cx))
            });
        vec![StageSlotContribution::new(
            StageSlotLocation::HeaderLeft,
            menu,
        )]
    }
}

pub struct VideoStagePresenter;

impl StagePresenter for VideoStagePresenter {
    fn key(&self) -> &'static str {
        "video"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Video { meta, .. } = ctx.stage else {
            return div().into_any_element();
        };
        let tab = ctx.services.engine.read(cx).active_tab();
        let lane = if tab.video_focus.graph == Some(analyzer_app::ReferenceScope::Gop)
            && tab.video_producer().is_some_and(|id| {
                crate::stores::engine_store::can_scan_references(&tab.session, id)
            }) {
            let lane = window.use_keyed_state("reference-scan-lane", cx, |_, _| {
                scan_lane::ReferenceLane::default()
            });
            lane.update(cx, |lane, cx| lane.render(ctx.services, cx))
        } else {
            None
        };
        render_video_stage(ctx.services, meta, contributions, lane, cx)
    }
}

fn channels(
    services: &AppServices,
    selected: ChannelView,
    frame: Option<&DecodedVideoFrame>,
) -> impl IntoElement {
    let svc = services.clone();
    let selected = frame.map_or(selected, |f| f.effective_channel(selected));
    let mut choices = Vec::new();
    if frame.is_none_or(|f| f.matrix().is_some()) {
        choices.push((ChannelView::Rgb, "RGB", t!("canvas_rgb")));
    }
    if let Some(f) = frame
        && f.matrix().is_none_or(|m| m.is_identity())
    {
        for channel in [
            ChannelView::LumaY,
            ChannelView::ChromaU,
            ChannelView::ChromaV,
        ] {
            if f.effective_channel(channel) == channel {
                let name = f.channel_label(channel);
                choices.push((channel, name, name.into()));
            }
        }
    } else {
        choices.push((ChannelView::LumaY, "Y", t!("canvas_luma")));
        if !frame.is_some_and(|f| f.layout() == PlaneLayout::Monochrome) {
            choices.extend([
                (ChannelView::ChromaU, "Cb", t!("canvas_cb")),
                (ChannelView::ChromaV, "Cr", t!("canvas_cr")),
            ]);
        }
    }
    let label = choices
        .iter()
        .find(|(id, ..)| *id == selected)
        .map_or("—", |c| c.1);
    tool("picture-channel")
        .label(label)
        .dropdown_caret(true)
        .tooltip(t!("canvas_channel"))
        .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |mut menu, _, _| {
            for (target, _, name) in choices.iter().cloned() {
                let engine = svc.engine.clone();
                menu = menu.item(
                    PopupMenuItem::new(name)
                        .checked(selected == target)
                        .on_click(move |_, w, cx| {
                            engine.update(cx, |store, cx| {
                                store.refresh_channel_view(target, Some(w), cx)
                            })
                        }),
                );
            }
            menu
        })
}

fn zoom_btn(
    services: &AppServices,
    icon: IconName,
    id: &'static str,
    factor: f32,
    tooltip: Cow<'static, str>,
    action: &'static dyn gpui::Action,
) -> Button {
    let viewport = services.viewport.clone();
    crate::components::icon_button(id, icon, tooltip.clone())
        .tooltip_with_action(tooltip, action, Some("AnalyzerWorkbench"))
        .on_click(move |_ev, _w, cx| {
            viewport.update(cx, |state, cx| {
                state.adjust_zoom(factor);
                cx.notify();
            });
        })
}

fn zoom_controls(services: &AppServices, zoom: Option<f32>, decoded: bool) -> gpui::Div {
    let reset = services.viewport.clone();
    let actual = reset.clone();
    crate::components::control_group()
        .child(zoom_btn(
            services,
            IconName::Minus,
            "zoom-out",
            1. / 1.25,
            t!("canvas_out"),
            &ZoomOut,
        ))
        .child(
            crate::components::choice("zoom-reset", zoom.is_none())
                .w(crate::design::metrics().small * 5.)
                .label(zoom.map_or_else(
                    || t!("canvas_fit").into_owned(),
                    |z| format!("{:.0}%", z * 100.),
                ))
                .tooltip_with_action(t!("canvas_fit_hint"), &ResetZoom, Some("AnalyzerWorkbench"))
                .on_click(move |_, _, cx| update_video(&reset, cx, VideoViewport::fit)),
        )
        .child(
            crate::components::choice("zoom-actual", zoom == Some(1.))
                .label("1:1")
                .disabled(!decoded)
                .tooltip(t!("canvas_original"))
                .on_click(move |_, _, cx| update_video(&actual, cx, VideoViewport::actual_size)),
        )
        .child(zoom_btn(
            services,
            IconName::Plus,
            "zoom-in",
            1.25,
            t!("canvas_in"),
            &ZoomIn,
        ))
}

fn picture_header(
    services: &AppServices,
    meta: &VideoMetaSummary,
    id: analyzer_core::FrameId,
    cx: &App,
) -> impl IntoElement {
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let pinned = tab.video_focus.comparison.and_then(|mode| match mode {
        analyzer_app::VideoComparison::Pinned(frame) => Some(frame),
        _ => None,
    });
    let can_pin = matches!(store.active_decode_state(), Some(DecodeState::Ready(_)));
    let current = tab.current_video_pin();
    let title = format!(
        "#{} · {} · {} · GOP #{}",
        current.map_or_else(|| id.0.to_string(), analyzer_app::VideoPin::label),
        meta.kind_badge,
        meta.codec,
        meta.gop_index
    );
    let svc = services.clone();
    let table = services.clone();
    let track = tab.session.frame(id).map(|f| f.track_id);
    // Per-record details can span several rows. Give them a persistent home
    // in the caption instead of changing the size of the image being probed.
    let details = |key: &'static str,
                   trigger: Button,
                   render: fn(&AppServices, &App) -> Option<AnyElement>| {
        let services = services.clone();
        Popover::new((key, id.0 as usize))
            .anchor(gpui::Anchor::BottomLeft)
            .trigger(trigger.dropdown_caret(true))
            .content(move |_, window, cx| {
                div()
                    .w((window.viewport_size().width - px(64.)).min(px(590.)))
                    .children(render(&services, cx))
            })
    };
    let issues = entity_issues(tab);
    let issue = issues.iter().min_by_key(|issue| issue.severity);
    let nals = tab
        .session
        .sub_units_of(id)
        .into_iter()
        .take(6)
        .map(|u| (u.id, u.label.clone()))
        .collect::<Vec<_>>();
    div()
        .id("video-caption")
        .w_full()
        .flex_none()
        .h(crate::design::metrics().toolbar)
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .overflow_x_scroll()
        .whitespace_nowrap()
        .text_size(crate::design::metrics().small)
        .bg(colors::bg_panel())
        .border_t_1()
        .border_color(colors::border())
        .child(
            crate::components::readout("video-title", title.clone())
                .flex_none()
                .child(title),
        )
        .when_some(issue, |el, issue| {
            use analyzer_core::DiagnosticSeverity;
            let (icon, ink) = match issue.severity {
                DiagnosticSeverity::Error => (IconName::CircleAlert, colors::danger()),
                DiagnosticSeverity::Warning => (IconName::TriangleAlert, colors::warning()),
                DiagnosticSeverity::Info => (IconName::Info, colors::config()),
            };
            let (name, description) = crate::widgets::evidence::describe(&tab.session, issue);
            let label = t!("bitstream_diagnostics_count", count = issues.len()).into_owned();
            el.child(details(
                "video-issues",
                tool("video-issues-button")
                    .icon(gpui_kit::component::Icon::new(icon).text_color(ink))
                    .label(label.clone())
                    .accessibility_label(format!("{label} · {name}"))
                    .tooltip(format!("{name} · {description}")),
                render_entity_diagnostics,
            ))
        })
        .child(div().flex_1())
        .when_some(track, |el, tid| {
            el.child(
                tool("vid-units")
                    .label(t!("canvas_bitstream"))
                    .icon(IconName::FileCode)
                    .dropdown_caret(true)
                    .tooltip(t!("canvas_syntax"))
                    .dropdown_menu_with_anchor(gpui::Anchor::BottomRight, move |mut menu, _, _| {
                        let item = |title: String, anchor| {
                            let target = table.clone();
                            PopupMenuItem::new(title).on_click(move |_, w, cx| {
                                target.dispatch(
                                    AppCommand::OpenInView {
                                        view: analyzer_app::AnalysisView::Bitstream,
                                        anchor,
                                    },
                                    Some(w),
                                    cx,
                                )
                            })
                        };
                        menu = menu
                            .item(item(
                                t!("export_track_config").into(),
                                EntityAnchor::TrackConfig(tid),
                            ))
                            .item(item(
                                t!("canvas_full", frame = id.0).into_owned(),
                                EntityAnchor::Frame(id),
                            ));
                        for (key, label) in &nals {
                            menu = menu.item(item(label.clone(), EntityAnchor::SubUnit(*key)));
                        }
                        menu
                    }),
            )
        })
        .map(|el| {
            let comparison = if pinned.is_some() {
                None
            } else {
                current.map(analyzer_app::VideoComparison::Pinned)
            };
            let label = pinned.map_or_else(
                || t!("canvas_pin").into(),
                |id| t!("top_unpin", frame = id.label()).into_owned(),
            );
            el.child(
                toggle(tool("pin-picture").label(label), pinned.is_some())
                    .disabled(pinned.is_none() && !can_pin)
                    .tooltip(t!("canvas_pin_hint"))
                    .on_click(move |_, w, cx| {
                        svc.dispatch(AppCommand::SetVideoComparison(comparison), Some(w), cx)
                    }),
            )
        })
        .child(crate::components::divider())
        .child(crate::widgets::inspector::stepper(services, false))
}

fn transport(services: &AppServices, cx: &App) -> Button {
    let preview = services.video_preview.clone();
    let state = preview.read(cx);
    let (label, icon, tip) = if state.shown().is_some() {
        (t!("video_pause"), IconName::Pause, t!("video_pause_hint"))
    } else {
        (t!("video_play"), IconName::Play, t!("video_play_hint"))
    };
    let disabled = state.disabled(cx);
    crate::components::action("video-play")
        .outline()
        .icon(icon)
        .label(label)
        .disabled(disabled.is_some())
        .tooltip(disabled.unwrap_or(tip))
        .on_click(move |_, _, cx| {
            preview.update(cx, crate::stores::VideoPreview::toggle);
        })
}

pub(crate) fn playing(
    services: &AppServices,
    step: analyzer_app::VideoStep,
    cx: &App,
) -> AnyElement {
    let image = services
        .video_preview
        .read(cx)
        .image()
        .or_else(|| services.engine.read(cx).active_render_image());
    let preview = services.video_preview.clone();
    let body = div()
        .id("video-preview")
        .size_full()
        .relative()
        .bg(colors::screen())
        .when_some(image, |el, image| {
            el.child(
                gpui::img(image)
                    .size_full()
                    .absolute()
                    .object_fit(gpui::ObjectFit::Contain),
            )
        })
        .on_click(move |_, _, cx| {
            if preview.read(cx).shown().is_some() {
                preview.update(cx, crate::stores::VideoPreview::toggle);
            }
        });
    let label = analyzer_app::VideoPin {
        frame: step.id,
        selection: step.selection,
    }
    .label();
    let caption = if let Some(at) = step.at {
        t!(
            "video_play_at",
            frame = label,
            time = analyzer_app::format_micros(at)
        )
    } else {
        t!("video_play_untimed", frame = label)
    };
    StageShell::new(body)
        .header_left(transport(services, cx))
        .header_left(
            div()
                .text_xs()
                .text_color(colors::text_secondary())
                .child(caption),
        )
        .into_any_element()
}

fn render_video_stage(
    services: &AppServices,
    meta: &VideoMetaSummary,
    contributions: Vec<StageSlotContribution>,
    lane: Option<gpui::Div>,
    cx: &App,
) -> AnyElement {
    let vp = services.viewport.read(cx);
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
        return div().into_any_element();
    };
    let decoded = store.active_decode_state().and_then(DecodeState::frame);
    let scene = store.reference_window(vp.video.reference_graph);
    let mut body = div()
        .id("video-stage-body")
        .size_full()
        .flex()
        .flex_col()
        .min_h_0()
        .overflow_y_scroll();
    if let Some(scene) = scene.as_ref()
        && tab.video_focus.graph.is_some()
    {
        body = body.child(references::render_graph(services, tab, scene, lane, cx));
    }
    let image = div()
        .flex_1()
        .min_h(crate::design::metrics().row * 4.)
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .bg(colors::screen())
        .text_color(gpui::white())
        .when(store.active_pair().is_some(), |el| el.p_2())
        .child(render_viewport_content(services, cx));
    body = body.child(image);
    let mut stage = StageShell::new(body).header_left(transport(services, cx));
    if let Some(scene) = &scene {
        stage = stage.header_left(references::controls(services, tab, scene, cx));
    } else if let Some(reason) = tab
        .video_producer()
        .and_then(|id| tab.session.reference_error(id))
    {
        let text = t!("canvas_ref_error", reason = reason).into_owned();
        stage = stage.header_left(
            crate::components::readout("video-reference-error", text.clone())
                .flex_none()
                .max_w(crate::design::metrics().small * 24.)
                .text_color(colors::warning())
                .text_xs()
                .truncate()
                .child(text.clone())
                .tooltip(move |w, cx| Tooltip::new(text.clone()).build(w, cx)),
        );
    }
    if matches!(
        store.active_decode_state(),
        Some(DecodeState::Undecodable { .. })
    ) {
        // A selected plane can survive a seek into a configuration that
        // only supports RGB display. Keep the way back to RGB available.
        if store.active_channel_view() != ChannelView::Rgb {
            let engine = services.engine.clone();
            stage = stage.header_right(
                tool("picture-channel")
                    .label("RGB")
                    .tooltip(t!("canvas_channel"))
                    .on_click(move |_, window, cx| {
                        engine.update(cx, |store, cx| {
                            store.refresh_channel_view(ChannelView::Rgb, Some(window), cx)
                        });
                    }),
            );
        }
        return stage
            .with_contributions(contributions)
            .footer(picture_header(services, meta, frame_id, cx))
            .into_any_element();
    }
    let hist = services.viewport.clone();
    stage = stage
        .header_right(channels(services, store.active_channel_view(), decoded))
        .header_right(
            toggle(
                crate::components::icon_button(
                    "hist-toggle",
                    IconName::ChartColumn,
                    t!("canvas_histogram"),
                ),
                vp.show_histogram,
            )
            .tooltip_with_action(
                t!("canvas_toggle_histogram"),
                &ToggleHistogram,
                Some("AnalyzerWorkbench"),
            )
            .on_click(move |_, _, cx| {
                hist.update(cx, |v, cx| {
                    v.show_histogram = !v.show_histogram;
                    cx.notify()
                })
            }),
        )
        .header_right(zoom_controls(services, vp.video.zoom, decoded.is_some()))
        .with_contributions(contributions);
    stage
        .footer(render_probe_and_histogram(services, cx))
        .footer(picture_header(services, meta, frame_id, cx))
        .into_any_element()
}
