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
use analyzer_app::{StageDataKind, VideoMetaSummary};
use analyzer_core::EntityAnchor;
use analyzer_decode::{ChannelView, DecodeState};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, Entity, InteractiveElement, IntoElement,
    MouseButton, ParentElement, PinchEvent, ScrollDelta, StatefulInteractiveElement as _, Styled,
    Window, assets::IconName, canvas, div, outline, prelude::FluentBuilder, px, rgb, size,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    tooltip::Tooltip,
};

use crate::{
    actions::{ResetZoom, ToggleHistogram, ZoomIn, ZoomOut},
    components::slots::{StageShell, StageSlotContribution},
    components::{StatusBadge, toggle, tool},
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

fn channels(services: &AppServices, selected: ChannelView) -> impl IntoElement {
    let svc = services.clone();
    let choices = [
        (ChannelView::Rgb, "RGB", "RGB · BT.709 有限范围"),
        (ChannelView::LumaY, "Y", "Y · 亮度"),
        (ChannelView::ChromaU, "Cb", "Cb · 蓝色色差（伪彩色）"),
        (ChannelView::ChromaV, "Cr", "Cr · 红色色差（伪彩色）"),
    ];
    let label = choices
        .iter()
        .find(|(id, ..)| *id == selected)
        .map_or("RGB", |c| c.1);
    tool("picture-channel")
        .label(label)
        .dropdown_caret(true)
        .tooltip("切换显示通道")
        .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |mut menu, _, _| {
            for (target, _, name) in choices {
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
    tooltip: &'static str,
    action: &'static dyn gpui::Action,
) -> Button {
    let viewport = services.viewport.clone();
    crate::components::icon_button(id, icon, tooltip)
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
            "缩小",
            &ZoomOut,
        ))
        .child(
            crate::components::choice("zoom-reset", zoom.is_none())
                .label(zoom.map_or_else(|| "适应".to_owned(), |z| format!("{:.0}%", z * 100.)))
                .tooltip_with_action("适应画布并居中", &ResetZoom, Some("AnalyzerWorkbench"))
                .on_click(move |_, _, cx| update_video(&reset, cx, VideoViewport::fit)),
        )
        .child(
            crate::components::choice("zoom-actual", zoom == Some(1.))
                .label("1:1")
                .disabled(!decoded)
                .tooltip("原始像素大小，居中已锁定的取样点")
                .on_click(move |_, _, cx| update_video(&actual, cx, VideoViewport::actual_size)),
        )
        .child(zoom_btn(
            services,
            IconName::Plus,
            "zoom-in",
            1.25,
            "放大",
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
    let title = format!(
        "#{} · {} · {} · GOP #{}",
        id.0, meta.kind_badge, meta.codec, meta.gop_index
    );
    let svc = services.clone();
    let table = services.clone();
    let track = tab.session.frame(id).map(|f| f.track_id);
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
        .child(div().flex_1())
        .when_some(track, |el, tid| {
            el.child(
                tool("vid-units")
                    .label("码流结构")
                    .icon(IconName::FileCode)
                    .dropdown_caret(true)
                    .tooltip("查看轨道配置、所在记录或 NAL 单元")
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
                            .item(item("轨道配置".into(), EntityAnchor::TrackConfig(tid)))
                            .item(item(format!("全部结构 #{}", id.0), EntityAnchor::Frame(id)));
                        for (key, label) in &nals {
                            menu = menu.item(item(label.clone(), EntityAnchor::SubUnit(*key)));
                        }
                        menu
                    }),
            )
        })
        .when(pinned.is_some() || can_pin, |el| {
            let comparison = if pinned.is_some() {
                None
            } else {
                Some(analyzer_app::VideoComparison::Pinned(id))
            };
            let label =
                pinned.map_or_else(|| "固定对照".into(), |id| format!("取消固定 #{}", id.0));
            el.child(
                toggle(tool("pin-picture").label(label), pinned.is_some())
                    .tooltip("固定当前帧，切换到同一轨道的另一帧后在相同坐标对照")
                    .on_click(move |_, w, cx| {
                        svc.dispatch(AppCommand::SetVideoComparison(comparison), Some(w), cx)
                    }),
            )
        })
        .child(crate::components::divider())
        .child(crate::widgets::inspector::stepper(services, false))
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
    if let Some(prediction) = store.active_prediction() {
        return prediction::render(services, prediction, contributions, cx);
    }
    let decoded = store.active_decode_state().and_then(DecodeState::frame);
    let scene = store.reference_window(vp.video.reference_graph);
    let size = vp.stage_size.get();
    let mut body = div().size_full().flex().flex_col().min_h_0();
    if let Some(scene) = scene.as_ref()
        && tab.video_focus.graph.is_some()
    {
        body = body.child(references::render_graph(services, tab, scene, lane, cx));
    } else if let Some(reason) = tab.session.reference_error(frame_id) {
        let text = format!("无法还原引用关系 · {reason}");
        body = body.child(
            crate::components::readout("video-reference-error", text.clone())
                .flex_none()
                .px_3()
                .py_1()
                .w_full()
                .text_color(colors::warning())
                .text_xs()
                .truncate()
                .child(text.clone())
                .tooltip(move |w, cx| Tooltip::new(text.clone()).build(w, cx)),
        );
    }
    let image = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .bg(colors::screen())
        .text_color(gpui::white())
        .when(store.active_pair().is_some(), |el| el.p_2())
        .child(render_viewport_content(services, cx));
    body = body
        .children(render_entity_diagnostics(services, cx))
        .child(image);
    let mut stage = StageShell::new(body);
    if decoded.is_some_and(|f| f.blocks.is_some()) {
        stage = stage.header_left(blocks::buttons(
            services,
            &vp.video,
            size.width < crate::design::metrics().small * 69.,
        ));
    } else if let Some(reason) = decoded.and_then(|f| f.block_error.as_ref()) {
        let reason = reason.to_string();
        stage = stage.header_left(
            crate::components::readout("video-blocks-unavailable", reason.clone())
                .text_xs()
                .text_color(colors::text_secondary())
                .child("无块数据")
                .tooltip(move |w, cx| Tooltip::new(reason.clone()).build(w, cx)),
        );
    }
    if let Some(scene) = &scene {
        stage = stage.header_left(references::controls(services, tab, scene, cx));
    }
    let hist = services.viewport.clone();
    stage = stage
        .header_right(channels(services, store.active_channel_view()))
        .header_right(
            toggle(
                crate::components::icon_button(
                    "hist-toggle",
                    IconName::ChartColumn,
                    "亮度或色度直方图",
                ),
                vp.show_histogram,
            )
            .tooltip_with_action("切换直方图", &ToggleHistogram, Some("AnalyzerWorkbench"))
            .on_click(move |_, _, cx| {
                hist.update(cx, |v, cx| {
                    v.show_histogram = !v.show_histogram;
                    cx.notify()
                })
            }),
        )
        .header_right(zoom_controls(services, vp.video.zoom, decoded.is_some()))
        .with_contributions(contributions);
    if decoded.is_some() {
        stage = stage.footer(render_probe_and_histogram(services, cx));
    }
    stage
        .footer(picture_header(services, meta, frame_id, cx))
        .into_any_element()
}
