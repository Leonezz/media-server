//! First inspection: source and poster on the left, actionable evidence
//! and tracks on the right. All samples come from the active immutable index.
use std::borrow::Cow;

use crate::{
    components::{
        StatusBadge, action, bytes,
        data::{action_row, empty, fact, hud, label_pair, picture, section, symbol},
        duration, tool,
    },
    design::{colors, metrics},
    stores::AppServices,
};
use analyzer_app::{
    AnalysisView, AppCommand, InspectorTab, ListViewTab, OverviewClock, OverviewImages,
    OverviewProjection, OverviewTrack, SessionState, TransportView,
};
use analyzer_core::{
    DiagnosticIssue, DiagnosticSeverity, EntityAnchor, FrameId, TrackKind, model::MediaTrack,
};
use gpui::{
    App, Div, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, assets::IconName, div,
    prelude::FluentBuilder as _, px, relative,
};
use gpui_kit::component::{Icon, Sizable as _};
use rust_i18n::t;

fn track_type(track: &MediaTrack) -> (IconName, Cow<'static, str>, String) {
    let (icon, name) = match track.kind {
        TrackKind::Video => (IconName::Film, t!("action_video")),
        TrackKind::Audio => (IconName::AudioLines, t!("action_audio")),
        TrackKind::Script => (IconName::FileCode, t!("overview_metadata")),
        TrackKind::Signaling => (IconName::Radio, t!("present_signaling")),
        TrackKind::Unknown => (IconName::FileCode, t!("overview_unknown_track")),
    };
    let mut details = vec![track.codec.short_name().to_owned()];
    if let Some(info) = &track.container_info {
        details.push(info.handler_fourcc.clone());
        if let Some(entry) = &info.sample_entry_fourcc {
            details.push(entry.clone());
        }
        if let Some(oti) = info.esds_object_type_indication {
            details.push(format!("OTI 0x{oti:02X}"));
        }
        if let Some(lang) = &info.language {
            details.push(lang.clone());
        }
        if info.flags.is_some_and(|flags| !flags.enabled) {
            details.push(t!("overview_track_disabled").into_owned());
        }
        if info.encrypted {
            details.push(t!("overview_track_encrypted").into_owned());
        }
    }
    if let (Some(width), Some(height)) = (track.width, track.height) {
        details.push(format!("{width} × {height}"));
    }
    if let Some(rate) = track.sample_rate {
        details.push(format!("{rate} Hz"));
    }
    if let Some(channels) = track.channels {
        details.push(t!("overview_channels", count = channels).into_owned());
    }
    (icon, name, details.join("   ·   "))
}

fn open_frame(services: &AppServices, frame: FrameId, w: &mut Window, cx: &mut App) {
    services.dispatch(
        AppCommand::OpenInView {
            view: AnalysisView::Video,
            anchor: EntityAnchor::Frame(frame),
        },
        Some(w),
        cx,
    );
}

fn poster_caption(selected: Option<FrameId>, frame: FrameId) -> String {
    match selected {
        Some(id) if id != frame => {
            t!("overview_damaged", frame = id.0, keyframe = frame.0).into_owned()
        }
        Some(_) => t!("overview_current", frame = frame.0).into_owned(),
        None => t!("overview_keyframe", frame = frame.0).into_owned(),
    }
}

fn poster(
    services: &AppServices,
    tab: &SessionState,
    images: &OverviewImages,
    compact: bool,
    cx: &App,
) -> Div {
    let Some(frame) = images.poster else {
        let audio = tab.view_available(AnalysisView::Audio);
        return empty(
            if audio {
                IconName::AudioLines
            } else {
                IconName::FileCode
            },
            if audio {
                t!("overview_audio")
            } else {
                t!("overview_no_preview")
            },
            if audio {
                t!("overview_audio_hint")
            } else {
                t!("overview_record_hint")
            },
        )
        .w_full()
        .h(px(160.))
        .bg(colors::bg_surface());
    };
    let entry = services.previews.read(cx).image(tab, frame, cx);
    let unavailable =
        matches!(entry, Some(None)) || tab.session.frame(frame).is_some_and(|f| f.is_corrupted);
    let placeholder = if unavailable {
        t!("overview_decode_failed")
    } else {
        t!("overview_loading")
    };
    let title = poster_caption(images.selected, frame);
    let target = services.clone();
    div()
        .flex_none()
        .when(compact, |el| {
            el.w(metrics().row * 4.).rounded(px(4.)).overflow_hidden()
        })
        .when(!compact, |el| el.w_full())
        .aspect_ratio(16. / 9.)
        .bg(colors::screen())
        .child(
            gpui::base::Button::new("overview-poster")
                .tab_stop(true)
                .accessibility_label(
                    t!("overview_view", label = title, frame = frame.0).into_owned(),
                )
                .size_full()
                .cursor_pointer()
                .child(picture(entry.flatten(), placeholder).when(!compact, |el| {
                    el.child(
                        div()
                            .absolute()
                            .bottom(px(9.))
                            .left(px(10.))
                            .child(hud(title)),
                    )
                }))
                .on_click(move |_, w, cx| open_frame(&target, frame, w, cx)),
        )
}

fn source_name(tab: &SessionState, model: &OverviewProjection<'_>) -> Div {
    use analyzer_app::OverviewSource;
    let origin = match model.source {
        OverviewSource::Indexing => t!("overview_indexing"),
        OverviewSource::Partial => t!("overview_partial"),
        OverviewSource::Frozen => t!("overview_frozen"),
        OverviewSource::Following => t!("overview_following"),
        OverviewSource::Pinned => t!("overview_held"),
        OverviewSource::Captured => t!("overview_capture"),
        OverviewSource::Reconstructed => t!("overview_reassembled"),
        OverviewSource::Elementary => t!("overview_elementary"),
        OverviewSource::Recording => t!("stage_local_file"),
    };
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(metrics().heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tab.title.clone()),
                )
                .child(StatusBadge::new(tab.session.format.short_label()).accent()),
        )
        .child(
            div()
                .text_size(metrics().small)
                .text_color(colors::text_secondary())
                .child(origin),
        )
}

fn source_details(services: &AppServices, model: &OverviewProjection<'_>) -> Div {
    let summary = model.summary;
    let (clock, span) = match model.clock {
        OverviewClock::DecodeMillis(ms) => (t!("overview_dts_span"), duration(ms)),
        OverviewClock::MediaDuration {
            millis,
            presentations,
        } => {
            let mut span = duration(millis);
            if presentations > 1 {
                span.push_str(&t!("overview_presentations", count = presentations));
            }
            (t!("overview_duration"), span)
        }
        OverviewClock::PresentationMicros(us) if us % 1000 == 0 => {
            (t!("overview_pts_span"), duration(us / 1000))
        }
        OverviewClock::PresentationMicros(us) => {
            (t!("overview_pts_span"), analyzer_app::format_micros(us))
        }
        OverviewClock::TrackLocal => (t!("stage_time_base"), t!("overview_independent").into()),
        OverviewClock::Unavailable => (t!("overview_clock"), t!("overview_unknown").into()),
    };
    let svc = services.clone();
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_col()
                .mt_1()
                .border_t_1()
                .border_color(colors::border())
                .pt_2()
                .child(fact(clock, span))
                .child(fact(t!("overview_indexed"), bytes(summary.total_bytes)))
                .child(fact(t!("overview_frames"), summary.frame_count.to_string()))
                .child(fact(
                    t!("filter_bar_keyframes"),
                    summary.keyframe_count.to_string(),
                ))
                .child(fact(
                    t!("interleave_packets"),
                    summary.packet_count.to_string(),
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .mt_1()
                .child(
                    action("overview-timing")
                        .outline()
                        .icon(IconName::ChartGantt)
                        .label(t!("overview_timing"))
                        .on_click(move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::SetAnalysisView(AnalysisView::Timing),
                                Some(w),
                                cx,
                            )
                        }),
                )
                .child({
                    let svc = services.clone();
                    action("overview-stream")
                        .outline()
                        .icon(IconName::Binary)
                        .label(t!("overview_bitstream"))
                        .on_click(move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::SetAnalysisView(AnalysisView::Bitstream),
                                Some(w),
                                cx,
                            );
                            svc.dispatch(
                                AppCommand::SetInspectorTab(InspectorTab::SyntaxHex),
                                Some(w),
                                cx,
                            )
                        })
                }),
        )
}

// A full-width poster can push even its own caption below the fold. On
// small screens keep the source and fallback frame next to a thumbnail,
// then show diagnostics before the full set of recording facts.
fn source_strip(
    services: &AppServices,
    tab: &SessionState,
    model: &OverviewProjection<'_>,
    images: &OverviewImages,
    cx: &App,
) -> Div {
    div()
        .flex_none()
        .w_full()
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .py_2()
        .bg(colors::bg_surface())
        .border_b_1()
        .border_color(colors::border())
        .when(images.poster.is_some(), |el| {
            el.child(poster(services, tab, images, true, cx))
        })
        .child(
            source_name(tab, model)
                .flex_1()
                .when_some(images.poster, |el, id| {
                    let fallback = images.selected.is_some_and(|selected| selected != id);
                    el.child(
                        div()
                            .text_size(metrics().small)
                            .text_color(if fallback {
                                colors::warning()
                            } else {
                                colors::text_secondary()
                            })
                            .child(poster_caption(images.selected, id)),
                    )
                }),
        )
}

fn track_row(services: &AppServices, item: &OverviewTrack<'_>) -> impl IntoElement + use<> {
    let track = item.track;
    let display_track = track.source_track_id.unwrap_or(track.id.0);
    let (icon, name, mut details) = track_type(track);
    if let Some(init) = item.initialization {
        details.push_str(&format!("   ·   moov #{}", init.0));
    }
    if let Some(reason) = &item.status_reason {
        details.push_str(&format!("   ·   {reason}"));
    }
    let color = match track.kind {
        TrackKind::Video => colors::field(),
        TrackKind::Audio => colors::audio(),
        _ => colors::text_secondary(),
    };
    let count = if track.container_info.is_some() && item.indexed_samples > 0 {
        t!("overview_indexed_samples", count = item.indexed_samples).into_owned()
    } else if item.indexed_samples == 0
        && let Some(declared) = item.declared_samples
    {
        t!("overview_declared_samples", count = declared).into_owned()
    } else {
        t!("overview_records", count = item.records).into_owned()
    };
    let command = item.open.clone();
    let target = services.clone();
    action_row(
        ("overview-track", track.id.0 as usize),
        t!(
            "overview_track_details",
            kind = name,
            codec = details,
            details = count,
            track = display_track
        )
        .into_owned(),
    )
    .child(symbol(icon, color))
    .child(label_pair(
        t!("overview_track", kind = name, track = display_track).into_owned(),
        details,
    ))
    .when_some(item.status.clone(), |el, status| {
        el.child(StatusBadge::new(status).tint(colors::warning()))
    })
    .child(
        div()
            .flex_none()
            .text_size(metrics().small)
            .text_color(colors::text_secondary())
            .child(count),
    )
    .child(
        Icon::new(IconName::ChevronRight)
            .xsmall()
            .text_color(colors::text_muted()),
    )
    .on_click(move |_, w, cx| target.dispatch(command.clone(), Some(w), cx))
}

fn tracks(services: &AppServices, tab: &SessionState, model: &OverviewProjection<'_>) -> Div {
    div()
        .flex_none()
        .flex()
        .flex_col()
        .child(section(t!("overview_tracks")))
        .children(model.tracks.iter().map(|t| track_row(services, t)))
        .when(model.tracks.is_empty(), |el| {
            el.child(
                div()
                    .py_3()
                    .text_color(colors::text_secondary())
                    .child(t!("overview_empty")),
            )
        })
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_1()
                .mt_1()
                .children(model.lists.iter().map(|g| {
                    let (icon, caption) = match g.list {
                        ListViewTab::Packets => (
                            IconName::Package,
                            t!("overview_packet_count", count = tab.session.packets.len())
                                .into_owned(),
                        ),
                        ListViewTab::Signaling => (
                            IconName::Radio,
                            t!("overview_signal_count", count = tab.session.signaling.len())
                                .into_owned(),
                        ),
                        ListViewTab::Transport => (
                            IconName::Network,
                            if tab.transport_view == TransportView::MediaOnly {
                                t!(
                                    "overview_restore_transport",
                                    count = tab.session.transport.len()
                                )
                                .into_owned()
                            } else {
                                t!(
                                    "overview_transport_count",
                                    count = tab.session.transport.len()
                                )
                                .into_owned()
                            },
                        ),
                        ListViewTab::MediaFrames => (
                            IconName::Film,
                            t!("overview_media_count", count = tab.session.frames.len())
                                .into_owned(),
                        ),
                    };
                    match g.action.as_ref() {
                        None => div()
                            .text_size(metrics().small)
                            .text_color(colors::text_muted())
                            .child(t!("overview_stripped"))
                            .into_any_element(),
                        Some(next) => {
                            let command = next.command.clone();
                            let svc = services.clone();
                            tool(("overview-records", g.list as usize))
                                .icon(icon)
                                .label(caption)
                                .text_color(colors::accent())
                                .on_click(move |_, w, cx| {
                                    svc.dispatch(command.clone(), Some(w), cx)
                                })
                                .into_any_element()
                        }
                    }
                })),
        )
}

fn problem_row(
    services: &AppServices,
    tab: &SessionState,
    issue: &DiagnosticIssue,
) -> impl IntoElement + use<> {
    let id = issue.id;
    let (ink, icon) = match issue.severity {
        DiagnosticSeverity::Error => (colors::danger(), IconName::CircleAlert),
        DiagnosticSeverity::Warning => (colors::warning(), IconName::TriangleAlert),
        DiagnosticSeverity::Info => (colors::field(), IconName::Info),
    };
    let position = issue
        .frame_id
        .map(|id| format!("#{}", id.0))
        .or_else(|| {
            issue
                .packet_id
                .map(|id| t!("status_packet", packet = id.0).into_owned())
        })
        .unwrap_or_else(|| t!("stage_source").into_owned());
    let (title, detail) = crate::widgets::evidence::describe(&tab.session, issue);
    let command = match (issue.code.as_str(), issue.frame_id) {
        ("DTS_ROLLBACK", Some(frame))
            if tab.session.format.layout() == analyzer_core::RecordLayout::Tags =>
        {
            AppCommand::TraceDecodeTime(frame)
        }
        ("CORRUPTED_FRAME", Some(frame)) => AppCommand::TraceFrame { frame, http: false },
        _ => AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::Issue(id),
        },
    };
    let svc = services.clone();
    action_row(
        ("overview-issue", id.0 as usize),
        format!("{position} · {title} · {detail}"),
    )
    .child(symbol(icon, ink))
    .child(label_pair(title.into_owned(), detail))
    .child(StatusBadge::new(position).tint(ink))
    .child(
        Icon::new(IconName::ChevronRight)
            .xsmall()
            .text_color(colors::text_muted()),
    )
    .on_click(move |_, w, cx| svc.dispatch(command.clone(), Some(w), cx))
}

fn summary(
    services: &AppServices,
    tab: &SessionState,
    model: &OverviewProjection<'_>,
    images: &OverviewImages,
    cx: &App,
) -> Div {
    let count = tab.session.diagnostics.len();
    let block = div()
        .flex_none()
        .flex()
        .flex_col()
        .gap_1()
        .pb_3()
        .border_b_1()
        .border_color(colors::rule());
    if count == 0 {
        let state = if tab.session.frames.is_empty() && tab.session.packets.is_empty() {
            t!("overview_waiting")
        } else if tab.coverage.is_some() {
            t!("overview_no_issues_indexed")
        } else {
            t!("overview_no_issues")
        };
        return block
            .child(
                section(state).child(
                    Icon::new(IconName::CircleCheck)
                        .with_size(metrics().icon)
                        .text_color(colors::good()),
                ),
            )
            .when(!images.keyframes.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .gap_2()
                        .mt_2()
                        .children(images.keyframes.iter().map(|&id| {
                            let svc = services.clone();
                            let image = services.previews.read(cx).image(tab, id, cx);
                            let placeholder = if image.is_some() {
                                t!("overview_unavailable")
                            } else {
                                t!("overview_reading")
                            };
                            let caption = tab
                                .session
                                .frame_time(id)
                                .map(|v| analyzer_app::format_micros(v.micros()))
                                .unwrap_or_default();
                            gpui::base::Button::new(("overview-key", id.0 as usize))
                                .tab_stop(true)
                                .accessibility_label(
                                    t!("overview_view_keyframe", label = caption, frame = id.0)
                                        .into_owned(),
                                )
                                .flex_1()
                                .min_w_0()
                                .max_w(px(144.))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .cursor_pointer()
                                .child(
                                    div()
                                        .w_full()
                                        .aspect_ratio(16. / 9.)
                                        .rounded(px(5.))
                                        .overflow_hidden()
                                        .child(picture(image.flatten(), placeholder)),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(metrics().small)
                                        .text_color(colors::text_secondary())
                                        .child(
                                            t!("overview_keyframe_n", frame = id.0).into_owned(),
                                        ),
                                )
                                .on_click(move |_, w, cx| open_frame(&svc, id, w, cx))
                        })),
                )
            });
    }
    let all = services.clone();
    let same = model.evidence.filter(|id| {
        count > 1
            && count == model.issues.len()
            && model.issues.iter().all(|issue| issue.frame_id == Some(*id))
    });
    let label = same.map_or_else(
        || t!("overview_issue_count", count = count).into_owned(),
        |id| t!("overview_record_issues", count = count, record = id.0).into_owned(),
    );
    block
        .child(
            section(label).child(
                tool("overview-problems")
                    .label(t!("overview_all"))
                    .icon(IconName::ArrowUpRight)
                    .text_color(colors::accent())
                    .on_click(move |_, w, cx| {
                        all.dispatch(
                            AppCommand::SetAnalysisView(AnalysisView::Bitstream),
                            Some(w),
                            cx,
                        );
                        all.dispatch(
                            AppCommand::SetInspectorTab(InspectorTab::Problems),
                            Some(w),
                            cx,
                        );
                    }),
            ),
        )
        .children(
            model
                .issues
                .iter()
                .map(|issue| problem_row(services, tab, issue)),
        )
        .when_some(model.evidence, |el, frame| {
            el.child(crate::widgets::evidence::frame_issue(services, tab, frame))
        })
}

pub(crate) fn render(services: &AppServices, width: f32, cx: &App) -> impl IntoElement + use<> {
    let tab = services.engine.read(cx).active_tab();
    let model = tab.overview();
    let images = tab.overview_images();
    let narrow = width < 810.;
    let body = div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .when(!narrow, |el| el.flex_1())
        .when(narrow, |el| el.w_full().px_3().py_2())
        .when(!narrow, |el| el.p_4())
        .child(summary(services, tab, &model, &images, cx))
        .child(tracks(services, tab, &model))
        .when(tab.session.diagnostics.is_empty(), |el| {
            el.child(
                div()
                    .pt_3()
                    .border_t_1()
                    .border_color(colors::rule())
                    .text_size(metrics().small)
                    .text_color(colors::text_secondary())
                    .child(t!("overview_hint")),
            )
        });
    div()
        .id(("source-overview", tab.id.0 as usize))
        .size_full()
        .overflow_y_scroll()
        .bg(colors::bg_panel())
        .child(if narrow {
            div()
                .w_full()
                .min_h_full()
                .flex()
                .flex_col()
                .child(source_strip(services, tab, &model, &images, cx))
                .child(
                    body.child(
                        div()
                            .flex_none()
                            .child(section(t!("overview_source")))
                            .child(source_details(services, &model)),
                    ),
                )
        } else {
            let sidebar = div()
                .flex_none()
                .flex()
                .flex_col()
                .w(relative(0.36))
                .min_w(px(265.))
                .max_w(px(650.))
                .bg(colors::bg_surface())
                .border_r_1()
                .border_color(colors::border())
                .child(poster(services, tab, &images, false, cx))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_4()
                        .child(source_name(tab, &model))
                        .child(source_details(services, &model)),
                );
            div()
                .w_full()
                .min_h_full()
                .flex()
                .child(sidebar)
                .child(body)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_poster_always_identifies_its_actual_frame() {
        assert_eq!(
            poster_caption(Some(FrameId(9)), FrameId(3)),
            "Current #9 damaged · Previewing keyframe #3"
        );
        assert!(poster_caption(Some(FrameId(7)), FrameId(7)).contains("Current picture"));
        assert!(poster_caption(None, FrameId(3)).contains("Keyframe"));
    }

    #[test]
    fn empty_or_unavailable_duration_is_distinct_from_a_valid_timestamp() {
        assert_eq!(duration(0), "00:00:00.000");
        assert_eq!(duration(-1), "—");
        assert_eq!(duration(3_605_123), "01:00:05.123");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1024), "1.00 KiB");
    }
}
