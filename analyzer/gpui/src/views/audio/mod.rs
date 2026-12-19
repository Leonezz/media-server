mod controls;
pub(crate) mod frame;
pub(crate) mod inspector;
mod spectrum;
mod waveform;
mod window;
use controls::{AudioTools, view_selector};
use gpui_kit::component::tooltip::Tooltip;
use rust_i18n::t;
use window::render_audio;
pub(crate) mod context;

use analyzer_app::{AnalysisView, AppCommand, AudioPlot, AudioScope, StageDataKind};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_decode::Spectrum;
use gpui::{
    AnyElement, App, Bounds, Context, ElementId, Hsla, InteractiveElement, IntoElement,
    ParentElement, PathBuilder, StatefulInteractiveElement as _, Styled, TextAlign, Window,
    assets::IconName, canvas, div, fill, point, prelude::FluentBuilder as _, px, rems, size,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    theme::ActiveTheme as _,
};

use crate::{
    components::segmented,
    components::slots::{StageShell, StageSlotContribution},
    design::colors,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::render_entity_diagnostics,
    },
    stores::{AppServices, AudioContextStore, ListenChannel, PlaybackStatus},
};

pub struct AudioStagePresenter;

impl StagePresenter for AudioStagePresenter {
    fn key(&self) -> &'static str {
        "audio"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Audio {
            frame_id, params, ..
        } = ctx.stage
        else {
            return div().into_any_element();
        };

        let tab = ctx.services.engine.read(cx).active_tab();
        let track_id = tab.session.frame(*frame_id).map(|f| f.track_id);
        let summary = tab.session.frame_time(*frame_id).map_or_else(
            || format!("{} B", params.byte_len),
            |at| {
                format!(
                    "PTS {} · {} B",
                    analyzer_app::format_micros(at.micros()),
                    params.byte_len
                )
            },
        );
        let width = ctx.services.viewport.read(cx).stage_size.get().width;
        let tools = AudioTools::for_width(width / crate::design::current().text_size.factor());
        let full = tab.analysis_view == AnalysisView::Audio;
        let ctx_view = full && tab.audio_focus.scope == AudioScope::Context;
        let mut body = div()
            .id((
                if ctx_view {
                    "audio-context-scroll"
                } else {
                    "audio-stage-scroll"
                },
                tab.id.0 as usize,
            ))
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .child(render_audio(ctx.services, *frame_id, window.rem_size(), cx));
        if let Some(diag) = render_entity_diagnostics(ctx.services, cx) {
            body = body.child(diag);
        }
        let mut shell = StageShell::new(body);
        if full {
            shell = shell.header_left(controls::scope_selector(
                ctx.services,
                tab.audio_focus.scope,
            ));
            if ctx_view {
                shell = shell.header_left(window::duration_selector(
                    ctx.services,
                    tab.audio_focus.seconds,
                    tools,
                    cx,
                ));
            } else {
                shell = shell.header_left(view_selector(ctx.services, tab.audio_focus.plot));
            }
        }
        let details = format!("#{} · {} · {summary}", frame_id.0, params.codec);
        shell = shell.header_right(
            crate::components::readout("audio-frame-summary", details.clone())
                .text_size(crate::design::metrics().small)
                .text_color(colors::text_secondary())
                .min_w_0()
                .truncate()
                .child(if tools.narrow() {
                    format!("#{}", frame_id.0)
                } else {
                    details.clone()
                })
                .tooltip(move |w, cx| Tooltip::new(details.clone()).build(w, cx)),
        );
        if ctx_view && let Some(actions) = window::transport(ctx.services, *frame_id, tools, cx) {
            shell = shell.footer(actions);
        }
        if let Some(tid) = track_id {
            let svc_cfg = ctx.services.clone();
            shell = shell.header_right(
                crate::components::icon_button(
                    "aud-track-cfg",
                    IconName::FileCode,
                    t!("audio_config"),
                )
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
            );
        }

        shell
            .header_right(crate::widgets::inspector::stepper(ctx.services, true))
            .with_contributions(contributions)
            .into_any_element()
    }
}
