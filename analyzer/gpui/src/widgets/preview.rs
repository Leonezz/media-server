//! A compact read-only view of the selected media for Timing and A/B.
//! Full inspection tools belong to the Audio and Video views.
use crate::{
    components::StatusBadge,
    design::colors,
    stores::{AppServices, EngineStore},
};
use analyzer_app::{AnalysisView, AppCommand, SessionState, StageDataKind};
use analyzer_decode::DecodeState;
use gpui::{
    App, IntoElement, ObjectFit, ParentElement, Styled, StyledImage as _, div, img,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};

#[derive(Clone, Copy)]
pub(super) enum PreviewRole {
    Timing,
    Primary,
    Secondary { unmatched: bool },
}

pub(super) fn render(
    services: &AppServices,
    store: &EngineStore,
    tab: &SessionState,
    role: PreviewRole,
    cx: &App,
) -> impl IntoElement {
    let secondary = matches!(role, PreviewRole::Secondary { .. });
    let unmatched = matches!(role, PreviewRole::Secondary { unmatched: true });
    let timing_view = matches!(role, PreviewRole::Timing);
    let frame = tab
        .selection
        .selected_frame
        .filter(|_| !unmatched)
        .and_then(|id| tab.session.frame(id));
    let mut details = String::new();
    let mut timing = String::new();
    let mut warning = false;
    let mut image = None;
    let message = if let Some(frame) = frame {
        details = format!(
            "#{}  {} · {}",
            frame.index,
            analyzer_app::frame_badge(&tab.session, frame),
            frame.codec.short_name()
        );
        let point = analyzer_app::TimingPoint::new(&tab.session, frame.id);
        let mut parts = Vec::new();
        if let Some(pts) = point.as_ref().and_then(|p| p.pts) {
            parts.push(format!("PTS {}", analyzer_app::format_micros(pts)));
        }
        if let Some(dts) = point.and_then(|p| p.dts) {
            parts.push(format!("DTS {}", analyzer_app::format_micros(dts)));
        }
        parts.push(format!("{} B", tab.session.frame_byte_len(frame.id)));
        timing = parts.join(" · ");
        warning = frame.is_corrupted || frame.is_error_propagated;
        if matches!(tab.stage_data, StageDataKind::Video { .. }) {
            match store.comparison_picture(tab) {
                Some((_, DecodeState::Undecodable { missing_prereq, .. }, _)) => {
                    warning = true;
                    missing_prereq.clone()
                }
                Some((channel, state, picture)) => {
                    warning |= matches!(state, DecodeState::CorruptedBestEffort { .. });
                    details.push_str(" · ");
                    details.push_str(channel.label());
                    image = picture;
                    "Picture unavailable".to_owned()
                }
                None => "Decoding…".to_owned(),
            }
        } else {
            frame.summary.clone()
        }
    } else if unmatched {
        "No matching frame. Try frame index or independent selections.".to_owned()
    } else if timing_view {
        "Select a media frame for a preview, or open the record in Bitstream.".to_owned()
    } else {
        "Select a frame to compare".to_owned()
    };
    let badge = if !secondary {
        StatusBadge::new("A · Active").accent()
    } else {
        StatusBadge::new("B · Comparison").config()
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
    let view = match tab.comparison_view() {
        AnalysisView::Timing => AnalysisView::Bitstream,
        view => view,
    };
    div()
        .when(timing_view, |el| el.w_full())
        .when(!timing_view, |el| el.flex_1())
        .min_w_0()
        .h_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .text_xs()
        .when(secondary, |el| {
            el.border_l_1().border_color(colors::border())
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
                            format!("Damaged · {details}")
                        } else {
                            details
                        }),
                )
                .when(timing_view, |el| {
                    el.child(
                        Button::new("open-preview-view")
                            .xsmall()
                            .ghost()
                            .label(format!("Open {}", view.label()))
                            .on_click(move |_, w, cx| {
                                more.dispatch(AppCommand::SetAnalysisView(view), Some(w), cx);
                            }),
                    )
                }),
        )
        .child(canvas)
        .when(!timing_view, |el| {
            el.child(
                div()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .truncate()
                    .text_color(colors::text_secondary())
                    .child(timing),
            )
        })
}
