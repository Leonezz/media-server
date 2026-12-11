use analyzer_app::AppCommand;
use analyzer_core::{EntityAnchor, StageDataKind};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    components::{KeyValueRow, PanelHeader, StatusBadge},
    presenters::registry::{StagePresenter, StageRenderContext},
    theme::colors,
};

pub struct AudioStagePresenter;

impl StagePresenter for AudioStagePresenter {
    fn key(&self) -> &'static str {
        "audio"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Audio {
            frame_id,
            params,
            av_offset_ms,
            envelope_window,
        } = ctx.stage
        else {
            return div().into_any_element();
        };

        let av_txt = av_offset_ms
            .map(|d| format!("{d:+} ms vs nearest video"))
            .unwrap_or_else(|| "No video track".to_owned());

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                PanelHeader::new()
                    .left(StatusBadge::new("AUDIO STAGE").audio())
                    .left(
                        div()
                            .text_xs()
                            .text_color(colors::text_primary())
                            .child(format!("Frame #{} · {}", frame_id.0, params.codec)),
                    )
                    .when(params.is_dtx, |h| {
                        h.right(StatusBadge::new("DTX / SILENCE").muted())
                    })
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(format!("PTS {}ms · {} B", params.pts_ms, params.byte_len)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap_4()
                    .child(
                        div()
                            .w_full()
                            .p_3()
                            .rounded_md()
                            .bg(colors::bg_panel())
                            .border_1()
                            .border_color(colors::border())
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_xs()
                                    .child(div().text_color(colors::text_secondary()).child(
                                        "Local Audio Frame Energy Window (click bar to step)",
                                    ))
                                    .child(div().text_color(colors::audio_emerald()).child(av_txt)),
                            )
                            .child(
                                div()
                                    .h(px(120.))
                                    .w_full()
                                    .bg(colors::bg_canvas())
                                    .border_1()
                                    .border_color(colors::border())
                                    .rounded_sm()
                                    .px_2()
                                    .py_2()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.))
                                    .children(envelope_window.bars.iter().enumerate().map(
                                        |(i, bar)| {
                                            let is_cur = i == envelope_window.current_pos;
                                            let h = px(if bar.is_dtx {
                                                3.0
                                            } else {
                                                10.0 + bar.energy * 86.0
                                            });
                                            let fid = bar.frame_id;
                                            let svc = ctx.services.clone();
                                            div()
                                                .id(("aud-env-bar", i))
                                                .flex_1()
                                                .h_full()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .on_click(move |_ev, window, cx| {
                                                    svc.dispatch(
                                                        AppCommand::SelectAnchor(
                                                            EntityAnchor::Frame(fid),
                                                        ),
                                                        Some(window),
                                                        cx,
                                                    );
                                                })
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .h(h)
                                                        .rounded_sm()
                                                        .bg(if bar.is_dtx {
                                                            colors::text_muted()
                                                        } else if is_cur {
                                                            colors::text_primary()
                                                        } else {
                                                            colors::audio_emerald()
                                                        })
                                                        .when(is_cur, |el| {
                                                            el.border_1().border_color(
                                                                colors::audio_emerald(),
                                                            )
                                                        }),
                                                )
                                        },
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .p_3()
                            .rounded_md()
                            .bg(colors::bg_panel())
                            .border_1()
                            .border_color(colors::border())
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(KeyValueRow::new("Codec:", params.codec.clone()))
                            .child(KeyValueRow::new(
                                "Sample Rate:",
                                params
                                    .sample_rate
                                    .map(|r| format!("{r} Hz"))
                                    .unwrap_or_else(|| "—".to_owned()),
                            ))
                            .child(KeyValueRow::new(
                                "Channels:",
                                params
                                    .channels
                                    .map(|c| c.to_string())
                                    .unwrap_or_else(|| "—".to_owned()),
                            ))
                            .child(KeyValueRow::new(
                                "Duration:",
                                params
                                    .duration_ms
                                    .map(|d| format!("{d} ms"))
                                    .unwrap_or_else(|| "—".to_owned()),
                            ))
                            .child(KeyValueRow::new(
                                "DTS / PTS:",
                                format!("{} / {} ms", params.dts_ms, params.pts_ms),
                            ))
                            .child(KeyValueRow::new(
                                "Approx Bitrate:",
                                params
                                    .approx_kbps
                                    .map(|k| format!("{k} kbps"))
                                    .unwrap_or_else(|| "—".to_owned()),
                            )),
                    ),
            )
            .into_any_element()
    }
}
