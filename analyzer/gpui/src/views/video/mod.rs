mod blocks;
mod coordinates;
mod dependencies;
mod filters;
pub(crate) mod inspector;
mod matrix;
mod paired;
mod picture;
mod probe;
use picture::{render_image_frame, render_viewport_content, update_video};
use probe::render_probe_and_histogram;
mod prediction;
mod reconstruction;
mod references;
mod scan_lane;

use analyzer_app::AppCommand;
use analyzer_app::{StageDataKind, VideoMetaSummary, project_reference_graph};
use analyzer_core::EntityAnchor;
use analyzer_decode::{ChannelView, DecodeState};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, Entity, InteractiveElement, IntoElement,
    MouseButton, ParentElement, PinchEvent, ScrollDelta, StatefulInteractiveElement as _, Styled,
    Window, assets::IconName, canvas, div, outline, prelude::FluentBuilder, px, rgb, size,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    separator::Separator,
    tooltip::Tooltip,
};

use crate::{
    actions::{ResetZoom, ToggleHistogram, ZoomIn, ZoomOut},
    components::StatusBadge,
    components::slots::{StageShell, StageSlotContribution},
    design::colors,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::render_entity_diagnostics,
    },
    stores::{AppServices, ViewportStore, viewport::VideoViewport},
};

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
        let lane = if ctx.services.engine.read(cx).active_tab().video_focus.graph
            == Some(analyzer_app::ReferenceScope::Gop)
        {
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

fn channel_btn(
    services: &AppServices,
    label: &'static str,
    target: ChannelView,
    current: ChannelView,
) -> Button {
    let services = services.clone();
    let is_sel = target == current;
    let btn = Button::new(("chan-btn", target as u8 as usize))
        .label(label)
        .tooltip(match target {
            ChannelView::Rgb => "RGB preview assuming BT.709 limited range",
            ChannelView::LumaY => "Luma (Y)",
            ChannelView::ChromaU => "Blue-difference chroma (Cb), false color",
            ChannelView::ChromaV => "Red-difference chroma (Cr), false color",
        })
        .selected(is_sel)
        .toggled(is_sel)
        .on_click(move |_ev, window, cx| {
            services.engine.update(cx, |store, cx| {
                store.refresh_channel_view(target, Some(window), cx);
            });
        });
    if is_sel { btn.primary() } else { btn.outline() }
}

fn zoom_btn(
    services: &AppServices,
    icon: IconName,
    id: &'static str,
    factor: f32,
    tooltip: &'static str,
    action: &'static dyn gpui::Action,
) -> Button {
    let viewport = services.viewport.clone();
    Button::new(id)
        .icon(icon)
        .tooltip_with_action(tooltip, action, Some("AnalyzerWorkbench"))
        .on_click(move |_ev, _w, cx| {
            viewport.update(cx, |state, cx| {
                state.adjust_zoom(factor);
                cx.notify();
            });
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GraphLayout {
    Alongside,
    Stacked,
    Focused,
}

fn graph_layout(stage: gpui::Size<gpui::Pixels>, row: gpui::Pixels) -> GraphLayout {
    if stage.width >= px(1120.) {
        GraphLayout::Alongside
    } else if stage.height < px(385.) + row * 6. {
        GraphLayout::Focused
    } else {
        GraphLayout::Stacked
    }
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
    let active_channel = store.active_channel_view();
    let show_hist = vp.show_histogram;
    let zoom = vp.video.zoom;

    let decoded = store.active_decode_state().and_then(DecodeState::frame);
    let dim_str = decoded
        .map(|f| (f.width, f.height))
        .or(meta.dimensions)
        .map(|(w, h)| format!("{w}×{h}"))
        .unwrap_or_else(|| "—".to_owned());
    let zoom_label = zoom
        .filter(|&z| z != 1.)
        .map_or_else(String::new, |z| format!("{:.0}% · ", z * 100.));
    let conversion = decoded
        .filter(|f| f.source_bit_depth > 8)
        .map_or_else(String::new, |f| format!("{}→8 bit · ", f.source_bit_depth));
    let right_info = format!(
        "{conversion}{zoom_label}{dim_str} · {} · {} · GOP #{}",
        meta.kind_badge, meta.codec, meta.gop_index
    );

    let vp_hist = services.viewport.clone();
    let vp_reset = services.viewport.clone();
    let vp_actual = services.viewport.clone();

    let tab = store.active_tab();
    let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
        return div().into_any_element();
    };
    if let Some(view) = store.active_prediction() {
        return prediction::render(services, view, contributions, cx);
    }
    let mut graph = project_reference_graph(&tab.session, frame_id, &tab.selection.lineage_stack);
    let usage = store.active_reference_usage();
    let graph_open =
        tab.analysis_view == analyzer_app::AnalysisView::Video && tab.video_focus.graph.is_some();
    if let Some(graph) = graph.as_mut() {
        if let Some(cell) = paired::locked_cell(services, cx)
            && cell.slice_index < graph.picture.slices.len()
            && tab.video_focus.graph == Some(analyzer_app::ReferenceScope::Block)
        {
            graph.slice_index = Some(cell.slice_index);
        } else if graph.slice_index.is_none() && graph.picture.slices.len() == 1 {
            graph.slice_index = Some(0);
        }
    }
    let picture = div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .child(render_viewport_content(services, cx));
    let surface = div().flex_1().min_h_0().w_full().flex().gap_2();
    let surface = if graph_open && let Some(graph) = &graph {
        let viewport = vp
            .video
            .reference_graph
            .filter(|v| v.source == tab.session.source_id)
            .unwrap_or_else(|| references::initial_view(tab, graph));
        let layout = graph_layout(vp.stage_size.get(), crate::design::metrics().row);
        let side_by_side = layout == GraphLayout::Alongside;
        let diagram = div()
            .flex_none()
            .overflow_hidden()
            .rounded_md()
            .border_1()
            .border_color(colors::border())
            .bg(colors::bg_panel())
            .when(side_by_side, |el| el.w(px(638.)).h_full())
            .when(!side_by_side, |el| {
                let fraction = if layout == GraphLayout::Focused {
                    0.65
                } else {
                    0.49
                };
                el.w_full().h(gpui::relative(fraction))
            })
            .child(references::render_graph(
                services, tab, graph, usage, viewport, lane, cx,
            ));
        if layout == GraphLayout::Focused {
            // The graph has its own scope, slice, scan and Close controls.
            // Keep the actual pixel probe and the shared timeline available.
            return div()
                .size_full()
                .p_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(picture)
                .child(diagram)
                .into_any_element();
        }
        surface
            .when(!side_by_side, |el| el.flex_col())
            .child(picture)
            .child(diagram)
    } else {
        surface.child(picture)
    };
    let (track_id, nalu_chips) = {
        let track_id = tab.session.frame(frame_id).map(|f| f.track_id);
        let chips: Vec<_> = tab
            .session
            .sub_units_of(frame_id)
            .into_iter()
            .take(6)
            .map(|su| (su.id, su.label.clone()))
            .collect();
        (track_id, chips)
    };
    let diag_card = render_entity_diagnostics(services, cx);
    let has_nalu_strip = !nalu_chips.is_empty() || track_id.is_some();

    let mut body = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .p_3()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2();

    if has_nalu_strip {
        let svc_cfg = services.clone();
        let svc_pin = services.clone();
        let pinned = tab.video_focus.comparison.and_then(|mode| match mode {
            analyzer_app::VideoComparison::Pinned(id) => Some(id),
            _ => None,
        });
        let can_pin = matches!(store.active_decode_state(), Some(DecodeState::Ready(_)));
        body = body.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap_1()
                .child(div().flex().items_center().flex_wrap().gap_1().children(
                    nalu_chips.into_iter().enumerate().map(|(i, (su_id, lbl))| {
                        let svc_su = services.clone();
                        Button::new(("vid-nalu-chip", i))
                            .label(lbl)
                            .xsmall()
                            .outline()
                            .on_click(move |_ev, window, cx| {
                                svc_su.dispatch(
                                    AppCommand::OpenInView {
                                        view: analyzer_app::AnalysisView::Bitstream,
                                        anchor: EntityAnchor::SubUnit(su_id),
                                    },
                                    Some(window),
                                    cx,
                                );
                            })
                    }),
                ))
                .when(
                    tab.analysis_view == analyzer_app::AnalysisView::Video
                        && (pinned.is_some() || can_pin),
                    |el| {
                        let (label, hint, comparison) = if let Some(id) = pinned {
                            (format!("Unpin #{}",id.0), "Remove the fixed comparison picture", None)
                        } else {
                            ("Pin frame".to_owned(),
                                "Keep this picture beside the next one you select. Both probes use the same coordinates.",
                                Some(analyzer_app::VideoComparison::Pinned(frame_id)))
                        };
                        el.child(
                            Button::new("pin-picture")
                                .xsmall()
                                .outline()
                                .label(label)
                                .selected(pinned.is_some())
                                .toggled(pinned.is_some())
                                .tooltip(hint)
                                .on_click(move |_, w, cx| {
                                    svc_pin.dispatch(AppCommand::SetVideoComparison(comparison), Some(w), cx)
                                }),
                        )
                    },
                )
                .when_some(track_id, |el, tid| {
                    el.child(
                        Button::new("vid-track-cfg")
                            .icon(IconName::FileCode)
                            .label("Track Config")
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, window, cx| {
                                svc_cfg.dispatch(
                                    AppCommand::OpenInView {
                                        view: analyzer_app::AnalysisView::Bitstream,
                                        anchor: EntityAnchor::TrackConfig(tid),
                                    },
                                    Some(window),
                                    cx,
                                );
                            }),
                    )
                }),
        );
    }
    if let Some(graph) = &graph {
        body = body.child(references::render_strip(services, tab, graph, usage, cx));
    } else if let Some(reason) = tab.session.reference_error(frame_id) {
        let label = format!("References unavailable · {reason}");
        body = body.child(
            div()
                .id("video-reference-error")
                .w_full()
                .flex_none()
                .truncate()
                .text_xs()
                .text_color(colors::text_secondary())
                .child(label.clone())
                .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx)),
        );
    }
    if let Some(diag) = diag_card {
        body = body.child(diag);
    }
    let body = body.child(surface);

    let mut shell = StageShell::new(body)
        .header_left(
            ButtonGroup::new("video-channel-group")
                .xsmall()
                .child(channel_btn(
                    services,
                    "RGB",
                    ChannelView::Rgb,
                    active_channel,
                ))
                .child(channel_btn(
                    services,
                    "Y",
                    ChannelView::LumaY,
                    active_channel,
                ))
                .child(channel_btn(
                    services,
                    "U",
                    ChannelView::ChromaU,
                    active_channel,
                ))
                .child(channel_btn(
                    services,
                    "V",
                    ChannelView::ChromaV,
                    active_channel,
                )),
        )
        .header_left(Separator::vertical().h(px(14.)))
        .header_left({
            let btn = Button::new("hist-toggle")
                .icon(IconName::ChartColumn)
                .xsmall()
                .tooltip_with_action(
                    "Toggle histogram",
                    &ToggleHistogram,
                    Some("AnalyzerWorkbench"),
                )
                .on_click(move |_ev, _w, cx| {
                    vp_hist.update(cx, |state, cx| {
                        state.show_histogram = !state.show_histogram;
                        cx.notify();
                    });
                });
            if show_hist {
                btn.primary()
            } else {
                btn.outline()
            }
        })
        .header_left(
            ButtonGroup::new("video-zoom-group")
                .xsmall()
                .outline()
                .child(zoom_btn(
                    services,
                    IconName::Minus,
                    "zoom-out",
                    1.0 / 1.25,
                    "Zoom out",
                    &ZoomOut,
                ))
                .child(
                    Button::new("zoom-reset")
                        .label("Fit")
                        .selected(zoom.is_none())
                        .toggled(zoom.is_none())
                        .tooltip_with_action(
                            "Fit and center the picture",
                            &ResetZoom,
                            Some("AnalyzerWorkbench"),
                        )
                        .on_click(move |_ev, _w, cx| {
                            vp_reset.update(cx, |state, cx| {
                                state.video.fit();
                                cx.notify();
                            });
                        }),
                )
                .child(
                    Button::new("zoom-actual")
                        .label("1:1")
                        .selected(zoom == Some(1.))
                        .toggled(zoom == Some(1.))
                        .disabled(decoded.is_none())
                        .tooltip("One screen pixel per video pixel · Center on a locked probe")
                        .on_click(move |_ev, _w, cx| {
                            update_video(&vp_actual, cx, VideoViewport::actual_size);
                        }),
                )
                .child(zoom_btn(
                    services,
                    IconName::Plus,
                    "zoom-in",
                    1.25,
                    "Zoom in",
                    &ZoomIn,
                )),
        );
    if let Some(frame) = decoded {
        if frame.blocks.is_some() {
            shell = shell.header_left(blocks::buttons(
                services,
                &vp.video,
                vp.stage_size.get().width < px(580.),
            ));
        } else if let Some(reason) = frame.block_error.clone() {
            shell = shell.header_left(
                div()
                    .id("video-blocks-unavailable")
                    .text_xs()
                    .whitespace_nowrap()
                    .text_color(colors::text_secondary())
                    .child("Blocks unavailable")
                    .tooltip(move |window, cx| Tooltip::new(reason.clone()).build(window, cx)),
            );
        }
    }
    let shell = shell
        .header_right(
            div()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(colors::text_secondary())
                .child(right_info),
        )
        .with_contributions(contributions);
    if decoded.is_some() {
        shell.footer(render_probe_and_histogram(services, cx))
    } else {
        shell
    }
    .into_any_element()
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    #[test]
    fn graph_keeps_the_diagram_in_view_for_short_stages() {
        let layout = |w, h, row| graph_layout(size(px(w), px(h)), px(row));
        assert_eq!(layout(780., 425., 42.), GraphLayout::Focused);
        assert_eq!(layout(980., 580., 28.), GraphLayout::Stacked);
        assert_eq!(layout(980., 580., 42.), GraphLayout::Focused);
        assert_eq!(layout(1180., 580., 42.), GraphLayout::Alongside);
    }
}
