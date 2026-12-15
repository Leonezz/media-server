mod controls;
pub(crate) mod frame;
pub(crate) mod inspector;
mod spectrum;
mod waveform;
mod window;
use controls::view_selector;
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
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    theme::ActiveTheme as _,
};

use crate::{
    components::slots::{StageShell, StageSlotContribution},
    components::{StatusBadge, segmented},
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
        _window: &mut Window,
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
        let scroll_id = if tab.analysis_view == AnalysisView::Audio
            && tab.audio_focus.scope == AudioScope::Context
        {
            (
                "audio-context-scroll",
                ctx.services.engine.read(cx).active_tab().id.0 as usize,
            )
        } else {
            ("audio-stage-scroll", frame_id.0 as usize)
        };
        let mut body = div()
            .id(scroll_id)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .child(render_audio(ctx.services, *frame_id, cx));

        if let Some(diag) = render_entity_diagnostics(ctx.services, cx) {
            body = body.child(diag);
        }

        let mut shell = StageShell::new(body)
            .header_left(StatusBadge::new("AUDIO").audio())
            .header_left(
                div()
                    .text_xs()
                    .text_color(colors::text_primary())
                    .child(format!("Frame #{} · {}", frame_id.0, params.codec)),
            )
            .header_right(
                div()
                    .text_xs()
                    .text_color(colors::text_secondary())
                    .child(summary),
            );

        if let Some(tid) = track_id {
            let svc_cfg = ctx.services.clone();
            shell = shell.header_right(
                Button::new("aud-track-cfg")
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
            );
        }

        shell.with_contributions(contributions).into_any_element()
    }
}
