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
    OverviewIssueGroup, OverviewProjection, OverviewTrack, SessionState, TransportView,
};
use analyzer_core::{DiagnosticSeverity, EntityAnchor, FrameId, TrackKind, model::MediaTrack};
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
                .child(StatusBadge::new(tab.session.summary.source_label().into_owned()).accent()),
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
    let display_track = track.source_track_id.map_or_else(
        || format!("T{}", track.id.0),
        |src| format!("T{} · ID {src}", track.id.0),
    );
    let (icon, name, mut details) = track_type(track);
    if let Some(init) = item.initialization {
        details.push_str(&format!("   ·   moov #{}", init.0));
    }
    if let Some(range) = item
        .gop_stats
        .and_then(|s| analyzer_core::format_duration_range_ms(s.min_interval_ms, s.max_interval_ms))
    {
        details.push_str(&format!(
            "   ·   {}",
            t!("overview_track_gop", range = range)
        ));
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

fn shows_keyframe_strip(model: &OverviewProjection<'_>, images: &OverviewImages) -> bool {
    model.actionable_count == 0 && !images.keyframes.is_empty()
}

fn observations_heading(model: &OverviewProjection<'_>) -> String {
    if model.advisory_group_count == 1 && model.advisory_count == 1 {
        t!("overview_notes_single").into_owned()
    } else if model.advisory_group_count == 1 {
        t!("overview_notes_one_group", count = model.advisory_count).into_owned()
    } else {
        t!(
            "overview_notes_many",
            groups = model.advisory_group_count,
            count = model.advisory_count
        )
        .into_owned()
    }
}

fn problems_heading(model: &OverviewProjection<'_>, same_frame: Option<FrameId>) -> String {
    let groups = model.issue_groups.len();
    let total = model.total_issue_count;
    let base = if let Some(id) = same_frame {
        t!(
            "overview_record_issues",
            record = id.0,
            count = model.actionable_count
        )
        .into_owned()
    } else if model.advisory_count > 0 {
        t!(
            "overview_issue_count_with_notes",
            count = model.actionable_count,
            notes = model.advisory_count
        )
        .into_owned()
    } else {
        t!("overview_issue_count", count = model.actionable_count).into_owned()
    };
    if groups < total {
        if groups == 1 {
            t!("overview_group_ratio_one", base = base, events = total).into_owned()
        } else {
            t!(
                "overview_group_ratio",
                base = base,
                groups = groups,
                events = total
            )
            .into_owned()
        }
    } else {
        base
    }
}

#[derive(Clone, Copy)]
struct PreviewGrid {
    columns: usize,
    max_width: gpui::Pixels,
}

impl PreviewGrid {
    fn new(width: f32, height: f32, count: usize) -> Self {
        // Up to six already-indexed keyframes. Reserve room for the source,
        // track list and diagnostics before enlarging the previews.
        let limit = if width < 500. {
            2
        } else if height >= 670. || width < 1060. {
            3
        } else {
            6
        };
        // Balance four samples as two pairs and don't reserve empty columns
        // beside a short clip's only row.
        let rows = count.div_ceil(limit).max(1);
        let columns = count.div_ceil(rows).max(1);
        let available = height - 380. - 30. * rows as f32;
        let max_width = (available / rows as f32 * 16. / 9.).clamp(150., 440.);
        Self {
            columns,
            max_width: px(max_width * crate::design::current().text_size.factor()),
        }
    }
}

fn keyframe_strip(
    services: &AppServices,
    tab: &SessionState,
    images: &OverviewImages,
    grid: PreviewGrid,
    cx: &App,
) -> Div {
    let preview = |&id: &FrameId| {
        let svc = services.clone();
        let image = services.previews.read(cx).image(tab, id, cx);
        let placeholder = if image.is_some() {
            t!("overview_unavailable")
        } else {
            t!("overview_reading")
        };
        let selection = tab
            .current_video_pin()
            .filter(|p| p.frame == id)
            .map(|p| p.selection)
            .unwrap_or_default();
        let caption = analyzer_app::VideoStep::at_selection(&tab.session, id, selection)
            .at
            .map(analyzer_app::format_micros)
            .unwrap_or_else(|| "—".to_owned());
        let label = t!("overview_view_keyframe", label = caption, frame = id.0).into_owned();
        gpui::base::Button::new(("overview-key", id.0 as usize))
            .tab_stop(true)
            .accessibility_label(label.clone())
            .tooltip(move |w, cx| {
                gpui_kit::component::tooltip::Tooltip::new(label.clone()).build(w, cx)
            })
            .flex_1()
            .min_w_0()
            .max_w(grid.max_width)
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
                    .flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .text_size(metrics().small)
                    .gap_1()
                    .child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .child(format!("#{}", id.0)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(colors::text_secondary())
                            .child(caption),
                    ),
            )
            .on_click(move |_, w, cx| open_frame(&svc, id, w, cx))
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .mt_2()
        .child(
            section(t!("filter_bar_keyframes")).child(
                div()
                    .text_size(metrics().small)
                    .text_color(colors::text_secondary())
                    .child("PTS"),
            ),
        )
        .children(images.keyframes.chunks(grid.columns).map(|row| {
            div()
                .w_full()
                .flex()
                .gap_2()
                .children(row.iter().map(preview))
                .children((row.len()..grid.columns).map(|_| div().flex_1().max_w(grid.max_width)))
        }))
}

fn open_problems_button(
    services: &AppServices,
    id: &'static str,
    label: Cow<'static, str>,
) -> impl IntoElement + use<> {
    let all = services.clone();
    tool(id)
        .label(label)
        .icon(IconName::ArrowUpRight)
        .text_color(colors::accent())
        .on_click(move |_, w, cx| {
            all.dispatch(AppCommand::ClearProblemGroupFilter, Some(w), cx);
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
        })
}

fn group_row(
    services: &AppServices,
    tab: &SessionState,
    item: &OverviewIssueGroup,
) -> impl IntoElement + use<> {
    let (ink, icon) = match item.group.severity {
        DiagnosticSeverity::Error => (colors::danger(), IconName::CircleAlert),
        DiagnosticSeverity::Warning => (colors::warning(), IconName::TriangleAlert),
        DiagnosticSeverity::Info => (colors::field(), IconName::Info),
    };
    let (title, detail, badge) = crate::widgets::evidence::describe_group(&tab.session, item);
    let command = item.open_worst.clone();
    let svc = services.clone();
    action_row(
        ("overview-group", item.group.worst_issue_id.0 as usize),
        format!("{badge} · {title} · {detail}"),
    )
    .child(symbol(icon, ink))
    .child(label_pair(title, detail))
    .child(StatusBadge::new(badge).tint(ink))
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
    grid: PreviewGrid,
    cx: &App,
) -> Div {
    let block = div()
        .flex_none()
        .flex()
        .flex_col()
        .gap_1()
        .pb_3()
        .border_b_1()
        .border_color(colors::rule());
    if model.total_issue_count == 0 {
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
            .when(shows_keyframe_strip(model, images), |el| {
                el.child(keyframe_strip(services, tab, images, grid, cx))
            });
    }
    if model.actionable_count == 0 {
        let state = if tab.coverage.is_some() {
            t!("overview_no_issues_indexed")
        } else {
            t!("overview_no_actionable")
        };
        return block
            .child(
                section(state).child(
                    Icon::new(IconName::CircleCheck)
                        .with_size(metrics().icon)
                        .text_color(colors::good()),
                ),
            )
            .when(shows_keyframe_strip(model, images), |el| {
                el.child(keyframe_strip(services, tab, images, grid, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .mt_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(colors::rule())
                    .child(
                        section(observations_heading(model)).child(open_problems_button(
                            services,
                            "overview-observations",
                            t!("overview_details"),
                        )),
                    )
                    .children(
                        model
                            .issue_groups
                            .iter()
                            .take(5)
                            .map(|group| group_row(services, tab, group)),
                    ),
            );
    }
    let same = model.evidence.filter(|id| {
        model.actionable_count > 1
            && model.total_issue_count == model.actionable_count
            && model
                .issue_groups
                .iter()
                .all(|g| g.group.worst_frame_id == Some(*id) && g.group.count == 1)
    });
    let label = problems_heading(model, same);
    block
        .child(section(label).child(open_problems_button(
            services,
            "overview-problems",
            t!("overview_all"),
        )))
        .children(
            model
                .issue_groups
                .iter()
                .take(5)
                .map(|group| group_row(services, tab, group)),
        )
        .when_some(model.evidence, |el, frame| {
            el.child(crate::widgets::evidence::frame_issue(services, tab, frame))
        })
}

pub(crate) fn render(
    services: &AppServices,
    (width, height): (f32, f32),
    cx: &App,
) -> impl IntoElement + use<> {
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
        .child(summary(
            services,
            tab,
            &model,
            &images,
            PreviewGrid::new(width, height, images.keyframes.len()),
            cx,
        ))
        .child(tracks(services, tab, &model))
        .when(model.actionable_count == 0, |el| {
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
                        .child(source_details(services, &model))
                        .when(height >= 780., |el| {
                            let current =
                                tab.inspected_frame().and_then(|id| tab.session.frame(id));
                            el.when_some(current, |el, frame| {
                                let time = tab
                                    .session
                                    .frame_time(frame.id)
                                    .map(|v| analyzer_app::format_micros(v.micros()))
                                    .unwrap_or_else(|| "—".to_owned());
                                el.child(
                                    // Source and record facts can share a translated label.
                                    div()
                                        .id("overview-selected-record")
                                        .mt_2()
                                        .pt_2()
                                        .border_t_1()
                                        .border_color(colors::border())
                                        .child(section(
                                            t!("overview_selected_record", frame = frame.id.0)
                                                .into_owned(),
                                        ))
                                        .child(fact("PTS", time))
                                        .child(fact(
                                            t!("stage_record_size"),
                                            bytes(tab.session.frame_byte_len(frame.id)),
                                        ))
                                        .child(fact(
                                            t!("overview_record_packets"),
                                            frame.packet_ids.len().to_string(),
                                        )),
                                )
                            })
                        }),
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
    fn previews_use_a_second_row_in_a_tall_desktop_window() {
        let short = PreviewGrid::new(1600., 540., 6);
        let tall = PreviewGrid::new(1600., 880., 6);
        assert_eq!((short.columns, tall.columns), (6, 3));
        assert!(tall.max_width > short.max_width);
        assert_eq!(PreviewGrid::new(440., 860., 6).columns, 2);
        assert_eq!(PreviewGrid::new(1440., 585., 3).columns, 3);
        assert_eq!(PreviewGrid::new(1440., 860., 4).columns, 2);
        assert_eq!(PreviewGrid::new(1440., 860., 0).columns, 1);
    }

    #[test]
    fn audio_track_badges_configuration_and_the_opened_stage_agree_with_playback() {
        use analyzer_app::{PreparedSession, StageDataKind, project_stage_data};
        use analyzer_inputs::Inputs;
        use analyzer_playback::AudioDecoder;

        let bytes = include_bytes!("../../../decode/tests/audio.mp4").as_slice();
        let session = Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
        let mut store = crate::stores::EngineStore::new(vec![(
            "audio".into(),
            None,
            PreparedSession::new(session),
        )]);
        let mut unknown = bytes.to_vec();
        let start = unknown.windows(4).position(|v| v == b"ec-3").unwrap();
        unknown[start..start + 4].copy_from_slice(b"xaud");
        let other = Inputs::from_bytes("opaque.mp4", unknown.into(), None).unwrap();
        let unsupported = crate::stores::EngineStore::new(vec![(
            "opaque".into(),
            None,
            PreparedSession::new(other),
        )]);
        let overview = unsupported.active_tab().overview();
        let sibling = &overview.tracks[2];
        assert!(sibling.status.is_some() && sibling.status_reason.is_some());

        for source in [1, 2, 3] {
            let tab = store.active_tab();
            let overview = tab.overview();
            let row = overview
                .tracks
                .iter()
                .find(|row| row.track.source_track_id == Some(source))
                .unwrap();
            let track = row.track.id;
            assert!(
                row.status.is_none(),
                "track {source}: {:?} {:?}",
                row.status,
                row.status_reason
            );
            assert!(row.status_reason.is_none());
            let StageDataKind::Config { sections, .. } = project_stage_data(
                crate::playback(),
                &tab.session,
                EntityAnchor::TrackConfig(track),
            ) else {
                panic!("missing track details")
            };
            assert!(
                sections
                    .iter()
                    .flat_map(|part| &part.rows)
                    .any(|row| row.key == t!("stage_track_preview")
                        && row.value == t!("stage_track_supported"))
            );
            store.engine.reduce(row.open.clone());
            let tab = store.active_tab();
            assert_eq!(tab.analysis_view, AnalysisView::Audio);
            let StageDataKind::Audio { frame_id, .. } = tab.stage_data else {
                panic!("missing audio stage for track {source}")
            };
            assert_eq!(tab.session.frame(frame_id).unwrap().track_id, track);
            assert!(
                crate::playback()
                    .audio()
                    .decode_audio(&tab.session, frame_id)
                    .is_ok()
            );
        }
    }

    #[test]
    fn media_picker_timeline_and_history_share_the_same_audio_tracks() {
        use analyzer_app::{PreparedSession, StageDataKind};
        use analyzer_inputs::Inputs;
        let bytes = include_bytes!("../../../decode/tests/audio.mp4").as_slice();
        let session = Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
        let mut store = crate::stores::EngineStore::new(vec![(
            "tracks".into(),
            None,
            PreparedSession::new(session),
        )]);
        let tracks: Vec<_> = store
            .active_tab()
            .presentation_lanes()
            .audio
            .iter()
            .map(|t| t.id)
            .collect();
        assert!(tracks.len() >= 2);
        store
            .engine
            .reduce(AppCommand::SetAnalysisView(AnalysisView::Audio));
        for &id in &tracks[..2] {
            store.engine.reduce(AppCommand::SelectMediaTrack(id));
            let tab = store.active_tab();
            let StageDataKind::Audio { frame_id, .. } = tab.stage_data else {
                panic!("audio")
            };
            assert_eq!(tab.session.frame(frame_id).unwrap().track_id, id);
            assert_eq!(tab.media_track(TrackKind::Audio), Some(id));
            assert_eq!(tab.time_target(0).unwrap().track, id);
        }
        store.engine.reduce(AppCommand::NavigateBack);
        assert_eq!(
            store.active_tab().media_track(TrackKind::Audio),
            Some(tracks[0])
        );
        store.engine.reduce(AppCommand::NavigateForward);
        assert_eq!(
            store.active_tab().media_track(TrackKind::Audio),
            Some(tracks[1])
        );
        store
            .engine
            .reduce(AppCommand::SetAnalysisView(AnalysisView::Timing));
        store
            .engine
            .reduce(AppCommand::FilterToTrack(Some(tracks[0])));
        assert_eq!(store.active_tab().presentation_lanes().audio.len(), 1);
        let selected = store.active_tab().inspected_frame().unwrap();
        assert_eq!(
            store.active_tab().session.frame(selected).unwrap().track_id,
            tracks[0]
        );
        assert!(store.active_tab().frame_visible(selected));
        store.engine.reduce(AppCommand::FilterToTrack(None));
        assert_eq!(store.active_tab().inspected_frame(), Some(selected));
        assert_eq!(
            store.active_tab().presentation_lanes().audio.len(),
            tracks.len()
        );
    }

    #[test]
    fn raw_audio_uses_the_reader_and_opens_with_its_own_configuration_and_probe() {
        use analyzer_app::{PreparedSession, StageDataKind};
        use analyzer_core::FrameKind;
        use analyzer_inputs::{Inputs, formats};
        use analyzer_playback::AudioDecoder;

        let bytes = include_bytes!("../../../decode/tests/audio.mp4").as_slice();
        let movie = Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
        for (source, format) in [(1, formats::MP3), (2, formats::AC3), (3, formats::EAC3)] {
            let track = movie
                .tracks
                .iter()
                .find(|t| t.source_track_id == Some(source))
                .unwrap();
            let mut raw = Vec::new();
            for frame in movie
                .frames
                .iter()
                .filter(|f| f.track_id == track.id && f.kind == FrameKind::Audio)
                .take(2)
            {
                raw.extend_from_slice(&movie.sample_bytes(frame, 4096).unwrap());
            }
            let name = format!("track.{}", format.profile.extension.unwrap());
            let session = Inputs::from_bytes(&name, raw.into(), None).unwrap();
            assert_eq!(session.format, format);
            let mut store =
                crate::stores::EngineStore::new(vec![(name, None, PreparedSession::new(session))]);
            let row = &store.active_tab().overview().tracks[0];
            assert!(row.status.is_none() && row.status_reason.is_none());
            store.engine.reduce(row.open.clone());
            let tab = store.active_tab();
            assert_eq!(tab.analysis_view, AnalysisView::Audio);
            let StageDataKind::Audio { frame_id, .. } = tab.stage_data else {
                panic!("raw audio did not open");
            };
            assert_eq!(tab.session.audio_configuration(frame_id), Some(frame_id));
            let pcm = crate::playback()
                .audio()
                .decode_audio(&tab.session, frame_id)
                .unwrap();
            assert!(pcm.probe.is_some());
            assert_eq!(pcm.layout.len(), usize::from(track.channels.unwrap()));
        }
    }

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

    #[test]
    fn overview_helpers_distinguish_healthy_long_gop_from_grouped_mixed_issues() {
        use analyzer_inputs::{
            ByteSource, FrameKind, MediaFrame, SessionBuilder, SessionOrigin, TrackId, demo, ingest,
        };
        let make_tab = |late_error: bool, add_pts_gaps: bool| {
            let demo =
                analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                    .unwrap();
            let key = demo
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::VideoKey)
                .unwrap()
                .clone();
            let mut video_track = demo.track(key.track_id).unwrap().clone();
            video_track.id = TrackId(0);
            let mut draft = ingest::IngestDraft {
                tracks: vec![video_track],
                ..Default::default()
            };
            let mut push = |ts: i64, kind: FrameKind, is_corrupted: bool| {
                let idx = draft.frames.len();
                draft.frames.push(MediaFrame {
                    id: FrameId(idx as u32),
                    index: idx,
                    track_id: TrackId(0),
                    dts_ms: ts,
                    pts_ms: ts,
                    kind,
                    is_corrupted,
                    sub_units: Vec::new(),
                    packet_ids: Vec::new(),
                    ..key.clone()
                });
            };
            let mut ts = 0i64;
            for i in 0..=65usize {
                if i > 0 {
                    let interval = match i {
                        1 => 4_033,
                        65 => 8_333,
                        n => 4_033 + ((n - 1) as i64) * 4_300 / 64,
                    };
                    let target = ts + interval;
                    let mut cur = ts + 250;
                    while cur < target {
                        push(cur, FrameKind::VideoDelta, false);
                        cur += 250;
                    }
                    ts = target;
                }
                push(ts, FrameKind::VideoKey, false);
            }
            if add_pts_gaps {
                for _ in 0..10 {
                    ts += 600;
                    push(ts, FrameKind::VideoDelta, false);
                }
            }
            if late_error {
                push(ts + 50, FrameKind::VideoDelta, true);
            }
            let session =
                SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording)
                    .finish(ByteSource::from_bytes("gop.flv", Vec::new().into()), draft)
                    .unwrap();
            SessionState::new(
                analyzer_app::SessionId(1),
                "rec".into(),
                None,
                false,
                session,
            )
            .0
        };

        let healthy_tab = make_tab(false, false);
        let healthy_images = healthy_tab.overview_images();
        let healthy_model = healthy_tab.overview();
        assert!(shows_keyframe_strip(&healthy_model, &healthy_images));
        assert_eq!(healthy_model.total_issue_count, 0);
        assert_eq!(
            healthy_model.tracks[0].gop_stats.and_then(
                |s| analyzer_core::format_duration_range_ms(s.min_interval_ms, s.max_interval_ms)
            ),
            Some("4033–8333 ms".to_owned())
        );

        let mixed_tab = make_tab(true, true);
        let mixed_images = mixed_tab.overview_images();
        let mixed_model = mixed_tab.overview();
        assert!(!shows_keyframe_strip(&mixed_model, &mixed_images));
        assert_eq!(
            problems_heading(&mixed_model, None),
            "Issues found: 11 · 2 groups / 11 events"
        );
        assert_eq!(mixed_model.issue_groups[0].group.code, "CORRUPTED_FRAME");
        assert_eq!(mixed_model.issue_groups[1].group.code, "PTS_DISCONTINUITY");
        assert_eq!(mixed_model.issue_groups[1].group.count, 10);
        assert_eq!(
            observations_heading(&mixed_model),
            "Diagnostic notes · 0 groups (0 records)"
        );
    }
}
