use analyzer_app::AppCommand;
use analyzer_core::{EntityAnchor, StageDataKind, SummaryRow, SummarySection};
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, Window, assets::IconName, div,
    prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    theme::ActiveTheme as _,
};

use crate::{
    components::StatusBadge,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::{render_entity_diagnostics, render_summary_section, render_syntax_highlights},
    },
    slots::{StageShell, StageSlotContribution},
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
        contributions: Vec<StageSlotContribution>,
        _window: &mut Window,
        cx: &mut App,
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

        let (track_id, spec_section) = {
            let store = ctx.services.engine.read(cx);
            let tab = store.active_tab();
            let frame = tab.session.frame(*frame_id);
            let pkt_count = tab.session.packets_of(*frame_id).len();
            let track_id = frame.map(|f| f.track_id);
            let byte_range = frame
                .map(|f| format!("0x{:x}..0x{:x}", f.byte_range.start, f.byte_range.end))
                .unwrap_or_else(|| "—".to_owned());
            let sec = SummarySection {
                title: format!("Audio Frame Spec · #{}", frame_id.0),
                rows: vec![
                    SummaryRow {
                        key: "Codec".to_owned(),
                        value: params.codec.clone(),
                    },
                    SummaryRow {
                        key: "Sample Rate".to_owned(),
                        value: params
                            .sample_rate
                            .map(|r| format!("{r} Hz"))
                            .unwrap_or_else(|| "—".to_owned()),
                    },
                    SummaryRow {
                        key: "Channels".to_owned(),
                        value: params
                            .channels
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "—".to_owned()),
                    },
                    SummaryRow {
                        key: "Duration".to_owned(),
                        value: params
                            .duration_ms
                            .map(|d| format!("{d} ms"))
                            .unwrap_or_else(|| "—".to_owned()),
                    },
                    SummaryRow {
                        key: "DTS / PTS".to_owned(),
                        value: format!("{} / {} ms", params.dts_ms, params.pts_ms),
                    },
                    SummaryRow {
                        key: "Approx Bitrate".to_owned(),
                        value: params
                            .approx_kbps
                            .map(|k| format!("{k} kbps"))
                            .unwrap_or_else(|| "—".to_owned()),
                    },
                    SummaryRow {
                        key: "Byte Range".to_owned(),
                        value: format!("{byte_range} ({} B)", params.byte_len),
                    },
                    SummaryRow {
                        key: "Track / Pkts".to_owned(),
                        value: format!(
                            "T#{} · {} pkts",
                            track_id.map(|t| t.0).unwrap_or(0),
                            pkt_count
                        ),
                    },
                ],
            };
            (track_id, sec)
        };

        let mut body = div()
            .id("audio-stage-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .flex()
            .flex_col()
            .gap_3();

        if let Some(diag) = render_entity_diagnostics(ctx.services, cx) {
            body = body.child(diag);
        }

        let mono_font = cx.theme().mono_font_family.clone();

        body = body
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
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(colors::text_secondary())
                                    .child("Neighboring Audio Frames (click card to step)"),
                            )
                            .child(div().text_color(colors::audio_emerald()).child(av_txt)),
                    )
                    .child(
                        div()
                            .w_full()
                            .py_1()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .children(envelope_window.bars.iter().enumerate().map(|(i, bar)| {
                                let is_cur = i == envelope_window.current_pos;
                                let bar_h = px(if bar.is_dtx {
                                    3.0
                                } else {
                                    6.0 + bar.energy * 32.0
                                });
                                let fid = bar.frame_id;
                                let svc = ctx.services.clone();
                                div()
                                    .id(("aud-env-bar", i))
                                    .w(px(64.))
                                    .p_1()
                                    .rounded_sm()
                                    .bg(if is_cur {
                                        colors::accent_blue_dim()
                                    } else {
                                        colors::bg_canvas()
                                    })
                                    .border_1()
                                    .border_color(if is_cur {
                                        colors::accent_blue()
                                    } else {
                                        colors::border()
                                    })
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(3.))
                                    .cursor_pointer()
                                    .on_click(move |_ev, window, cx| {
                                        svc.dispatch(
                                            AppCommand::SelectAnchor(EntityAnchor::Frame(fid)),
                                            Some(window),
                                            cx,
                                        );
                                    })
                                    .child(
                                        div()
                                            .font_family(mono_font.clone())
                                            .text_size(px(10.))
                                            .text_color(if is_cur {
                                                colors::text_primary()
                                            } else {
                                                colors::text_muted()
                                            })
                                            .child(format!("#{}", fid.0)),
                                    )
                                    .child(
                                        div()
                                            .w(px(18.))
                                            .h(px(40.))
                                            .rounded_sm()
                                            .bg(colors::bg_surface())
                                            .flex()
                                            .items_end()
                                            .justify_center()
                                            .pb(px(2.))
                                            .child(div().w(px(10.)).h(bar_h).rounded_sm().bg(
                                                if bar.is_dtx {
                                                    colors::text_muted()
                                                } else if is_cur {
                                                    colors::accent_blue()
                                                } else {
                                                    colors::audio_emerald()
                                                },
                                            )),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font.clone())
                                            .text_size(px(9.5))
                                            .text_color(colors::text_secondary())
                                            .child(if bar.is_dtx {
                                                "DTX".to_owned()
                                            } else {
                                                format!("{}ms", bar.dts_ms)
                                            }),
                                    )
                            })),
                    ),
            )
            .child(render_summary_section(&spec_section, cx));

        if let Some(highlights) = render_syntax_highlights(ctx.services, cx) {
            body = body.child(highlights);
        }

        let mut shell = StageShell::new(body)
            .header_left(StatusBadge::new("AUDIO STAGE").audio())
            .header_left(
                div()
                    .text_xs()
                    .text_color(colors::text_primary())
                    .child(format!("Frame #{} · {}", frame_id.0, params.codec)),
            )
            .when(params.is_dtx, |s| {
                s.header_right(StatusBadge::new("DTX / SILENCE").muted())
            })
            .header_right(
                div()
                    .text_xs()
                    .text_color(colors::text_secondary())
                    .child(format!("PTS {}ms · {} B", params.pts_ms, params.byte_len)),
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
                            AppCommand::SelectAnchor(EntityAnchor::TrackConfig(tid)),
                            Some(window),
                            cx,
                        );
                    }),
            );
        }

        shell.with_contributions(contributions).into_any_element()
    }
}
