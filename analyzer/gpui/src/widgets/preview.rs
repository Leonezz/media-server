//! A compact read-only view of the selected media for Timing and A/B.
//! Full inspection tools belong to the Audio and Video views.
use crate::{
    components::{StatusBadge, tool},
    design::colors,
    stores::{AppServices, EngineStore},
};
use analyzer_app::{AnalysisView, AppCommand, SessionState, StageDataKind};
use analyzer_decode::DecodeState;
use gpui::{
    App, IntoElement, ObjectFit, ParentElement, Styled, StyledImage as _, div, img,
    prelude::FluentBuilder, px,
};
use rust_i18n::t;

#[derive(Clone, Copy)]
pub(super) enum PreviewRole {
    Timing,
    Primary,
    Secondary { unmatched: bool, stacked: bool },
}

pub(super) fn render(
    services: &AppServices,
    store: &EngineStore,
    tab: &SessionState,
    role: PreviewRole,
    cx: &App,
) -> impl IntoElement {
    let secondary = matches!(role, PreviewRole::Secondary { .. });
    let unmatched = matches!(
        role,
        PreviewRole::Secondary {
            unmatched: true,
            ..
        }
    );
    let stacked = matches!(role, PreviewRole::Secondary { stacked: true, .. });
    let timing_view = matches!(role, PreviewRole::Timing);
    let frame = tab
        .selection
        .selected_frame
        .filter(|_| !unmatched)
        .and_then(|id| tab.session.frame(id));
    let mut details = String::new();
    let mut timing = Vec::new();
    let mut warning = false;
    let mut image = None;
    let message = if let Some(frame) = frame {
        details = match (&tab.stage_data, tab.current_video_pin()) {
            (StageDataKind::Video { meta, .. }, Some(pin)) => {
                format!("#{}  {} · {}", pin.label(), meta.kind_badge, meta.codec)
            }
            _ => format!(
                "#{}  {} · {}",
                frame.index,
                analyzer_app::frame_badge(&tab.session, frame),
                frame.codec.short_name()
            ),
        };
        if timing_view {
            details = match &tab.stage_data {
                StageDataKind::Audio { .. } => t!("inspector_audio_preview").into_owned(),
                StageDataKind::Video { meta, .. } => {
                    let mut title = t!("inspector_video_preview").into_owned();
                    if let Some((width, height)) = meta.dimensions {
                        title.push_str(&format!(" · {width} × {height}"));
                    }
                    title
                }
                _ => t!("inspector_video_preview").into_owned(),
            };
        }
        let point = (!timing_view)
            .then(|| analyzer_app::TimingPoint::for_preview(tab, frame.id))
            .flatten();
        if let Some(pts) = point.as_ref().and_then(|p| p.pts) {
            timing.push(("PTS", analyzer_app::format_micros(pts)));
        }
        if let Some(dts) = point.and_then(|p| p.dts) {
            timing.push(("DTS", analyzer_app::format_micros(dts)));
        }
        warning = frame.is_corrupted || frame.is_error_propagated;
        if matches!(tab.stage_data, StageDataKind::Video { .. }) {
            match store.comparison_picture(tab) {
                Some((_, DecodeState::Undecodable { missing_prereq, .. }, Some(surface))) => {
                    image = Some(surface);
                    details.push_str(" · ");
                    details.push_str(&t!("preview_display_only"));
                    missing_prereq.to_string()
                }
                Some((_, DecodeState::Undecodable { missing_prereq, .. }, _)) => {
                    warning = true;
                    missing_prereq.to_string()
                }
                Some((channel, state, picture)) => {
                    warning |= matches!(state, DecodeState::CorruptedBestEffort { .. });
                    details.push_str(" · ");
                    details.push_str(
                        state
                            .frame()
                            .map_or_else(|| channel.label(), |f| f.channel_label(channel)),
                    );
                    image = picture;
                    t!("preview_no_picture").into_owned()
                }
                None => t!("pair_decoding").into_owned(),
            }
        } else {
            frame.summary.clone()
        }
    } else if unmatched {
        t!("preview_no_match").into_owned()
    } else if timing_view {
        t!("preview_select").into_owned()
    } else {
        t!("preview_choose").into_owned()
    };
    let badge = if !secondary {
        StatusBadge::new(t!("preview_current")).accent()
    } else {
        StatusBadge::new(t!("preview_ref")).config()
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
    let canvas = if frame.is_some() && matches!(tab.stage_data, StageDataKind::Audio { .. }) {
        canvas.child(crate::views::audio::frame::compare(services, tab, cx))
    } else if let Some(image) = image {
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

    let more = services.clone();
    let reading = if timing_view {
        store.audio_for(tab).and_then(Result::ok).and_then(|a| {
            let index = crate::views::audio::frame::channel_index(services, tab, a, cx);
            crate::stores::viewport::ChannelReading::at(tab, a, index)
        })
    } else {
        None
    };
    let view = match tab.comparison_view() {
        AnalysisView::Timing => AnalysisView::Bitstream,
        view => view,
    };
    div()
        .when(timing_view, |el| el.size_full())
        .when(!timing_view, |el| el.flex_1())
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .text_xs()
        .when(secondary, |el| {
            el.when(stacked, |el| el.border_t_1())
                .when(!stacked, |el| el.border_l_1())
                .border_color(colors::border())
        })
        .when(!timing_view, |el| {
            el.child(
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
        })
        .child(
            div()
                .flex()
                .flex_none()
                .w_full()
                .gap_1()
                .items_center()
                .px_2()
                .py_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(if warning {
                            colors::warning()
                        } else {
                            colors::text_secondary()
                        })
                        .child(if warning {
                            t!("preview_damaged", reason = details).into_owned()
                        } else {
                            details
                        }),
                )
                .when(timing_view, |el| {
                    el.child(
                        tool("open-preview-view")
                            .label(t!("preview_view", target = view.label()).into_owned())
                            .on_click(move |_, w, cx| {
                                if view == AnalysisView::Audio
                                    && let Some(reading) = reading.clone()
                                {
                                    crate::views::audio::frame::choose_channel(
                                        &more, reading, false, cx,
                                    );
                                }
                                more.dispatch(AppCommand::SetAnalysisView(view), Some(w), cx);
                            }),
                    )
                }),
        )
        .child(canvas)
        .when_some(frame, |el, frame| {
            if timing_view {
                let fields: Vec<_> = super::inspector::record_sizes(&tab.session, frame.id)
                    .skip(1)
                    .collect();
                return el.when(!fields.is_empty(), |el| {
                    el.child(
                        super::inspector::group().children(
                            fields
                                .into_iter()
                                .map(|(label, n)| super::inspector::value(label, n)),
                        ),
                    )
                });
            }
            let caption = timing
                .into_iter()
                .map(|(key, value)| format!("{key} {value}"))
                .chain([format!("{} B", tab.session.frame_byte_len(frame.id))])
                .collect::<Vec<_>>()
                .join(" · ");
            el.child(
                div()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .truncate()
                    .text_color(colors::text_secondary())
                    .child(caption),
            )
        })
}
