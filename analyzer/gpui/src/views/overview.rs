//! A source summary backed by the active immutable snapshot. Keep the cost of
//! the initial paint independent of the number of frames and diagnostics.
use analyzer_app::{
    AnalysisView, AppCommand, InspectorTab, ListViewTab, OverviewClock, OverviewProjection,
    OverviewTrack, SessionState, StageDataKind,
};
use analyzer_core::{DiagnosticSeverity, EntityAnchor, TrackKind, model::MediaTrack};
use gpui::{
    App, Div, FontWeight, InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window, assets::IconName, div,
    img, prelude::FluentBuilder as _, px,
};
use gpui_kit::component::{
    Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{
    components::{MetricCard, card, card_title, heading},
    design::colors,
    stores::AppServices,
};

use crate::components::{bytes, duration};

fn track_type(track: &MediaTrack) -> (IconName, &'static str, String) {
    let (icon, name) = match track.kind {
        TrackKind::Video => (IconName::Film, "Video"),
        TrackKind::Audio => (IconName::AudioLines, "Audio"),
        TrackKind::Script => (IconName::FileCode, "Metadata"),
        TrackKind::Signaling => (IconName::Radio, "Signaling"),
    };
    let mut details = vec![track.codec.short_name().to_owned()];
    if let (Some(width), Some(height)) = (track.width, track.height) {
        details.push(format!("{width} × {height}"));
    }
    if let Some(rate) = track.sample_rate {
        details.push(format!("{rate} Hz"));
    }
    if let Some(channels) = track.channels {
        details.push(format!("{channels} ch"));
    }
    (icon, name, details.join("   ·   "))
}

fn track_row(services: &AppServices, item: &OverviewTrack<'_>) -> impl IntoElement + use<> {
    let track = item.track;
    let (icon, name, details) = track_type(track);
    let count = item.records;
    let amount = if count == 1 {
        "1 record".into()
    } else {
        format!("{count} records")
    };
    let kind = track.kind;
    let track_id = track.id;
    let command = item.open.clone();
    let services = services.clone();
    gpui::base::Button::new(("overview-track", track_id.0 as usize))
        .accessibility_label(format!(
            "Inspect {name} track {} · {details} · {amount}",
            track_id.0
        ))
        .tab_stop(true)
        .w_full()
        .flex()
        .items_center()
        .h(px(64.))
        .gap_3()
        .px_4()
        .cursor_pointer()
        .border_b_1()
        .border_color(colors::border())
        .hover(|row| row.bg(colors::bg_elevated()))
        .child(Icon::new(icon).text_color(match kind {
            TrackKind::Video => colors::field(),
            TrackKind::Audio => colors::audio(),
            _ => colors::text_secondary(),
        }))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(format!("{name}   #{}", track_id.0)),
                )
                .child(
                    div()
                        .text_xs()
                        .truncate()
                        .text_color(colors::text_secondary())
                        .child(details),
                ),
        )
        .child(
            div()
                .text_xs()
                .text_color(colors::text_muted())
                .child(amount),
        )
        .child(
            Icon::new(IconName::ChevronRight)
                .small()
                .text_color(colors::text_muted()),
        )
        .on_click(move |_, w, cx| services.dispatch(command.clone(), Some(w), cx))
}

fn diagnostics(services: &AppServices, tab: &SessionState, model: &OverviewProjection<'_>) -> Div {
    let issues = &tab.session.diagnostics;
    let all = services.clone();
    let mut block = card().flex_1().child(card_title("Stream diagnostics").when(
        !issues.is_empty(),
        |row| {
            row.child(
                Button::new("overview-problems")
                    .ghost()
                    .xsmall()
                    .label(format!("All {} problems", issues.len()))
                    .icon(IconName::ArrowUpRight)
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
            )
        },
    ));
    if issues.is_empty() {
        let empty = tab.session.frames.is_empty() && tab.session.packets.is_empty();
        return block.child(
            div()
                .flex()
                .flex_col()
                .p_5()
                .gap_2()
                .child(
                    Icon::new(if empty {
                        IconName::Clock
                    } else {
                        IconName::CircleCheck
                    })
                    .text_color(if empty {
                        colors::text_muted()
                    } else {
                        colors::accent()
                    }),
                )
                .child(heading(if empty {
                    "Waiting for records"
                } else {
                    "No issues reported"
                }))
                .child(
                    div()
                        .text_sm()
                        .text_color(colors::text_secondary())
                        .child(if empty {
                            "Open a source or wait for capture data."
                        } else {
                            "Stream Doctor found no issues in the indexed records."
                        }),
                ),
        );
    }
    for issue in &model.issues {
        let id = issue.id;
        let color = match issue.severity {
            DiagnosticSeverity::Error => colors::danger(),
            DiagnosticSeverity::Warning => colors::warning(),
            DiagnosticSeverity::Info => colors::field(),
        };
        let location = issue
            .frame_id
            .map(|id| format!("Frame #{}", id.0))
            .or_else(|| issue.packet_id.map(|id| format!("Packet #{}", id.0)))
            .unwrap_or_else(|| "Source".to_owned());
        let target = services.clone();
        block = block.child(
            gpui::base::Button::new(("overview-issue", id.0 as usize))
                .accessibility_label(format!(
                    "{} · {} · {location}",
                    issue.severity.label(),
                    issue.title
                ))
                .tab_stop(true)
                .w_full()
                .cursor_pointer()
                .flex()
                .items_center()
                .gap_3()
                .px_4()
                .py_3()
                .border_b_1()
                .border_color(colors::border())
                .hover(|el| el.bg(colors::bg_elevated()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(color)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(issue.severity.label()),
                                )
                                .child(div().truncate().text_sm().child(issue.title.clone())),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(colors::text_secondary())
                                .child(issue.detail.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(colors::text_muted())
                        .child(location),
                )
                .child(
                    Icon::new(IconName::ChevronRight)
                        .small()
                        .text_color(colors::text_muted()),
                )
                .on_click(move |_, w, cx| {
                    target.dispatch(
                        AppCommand::OpenInView {
                            view: AnalysisView::Bitstream,
                            anchor: EntityAnchor::Issue(id),
                        },
                        Some(w),
                        cx,
                    );
                }),
        );
    }
    block.when_some(model.evidence, |el, frame| {
        el.child(crate::widgets::evidence::frame_issue(services, tab, frame))
    })
}

fn open_view(services: &AppServices, view: AnalysisView, w: &mut Window, cx: &mut App) {
    services.dispatch(AppCommand::SetAnalysisView(view), Some(w), cx);
    if view == AnalysisView::Bitstream {
        services.dispatch(
            AppCommand::SetInspectorTab(InspectorTab::SyntaxHex),
            Some(w),
            cx,
        );
    }
}

fn source_header(
    services: &AppServices,
    tab: &SessionState,
    model: &OverviewProjection<'_>,
    tiny: bool,
) -> Div {
    let source_type = model.source_label;
    let format = div()
        .text_color(colors::accent())
        .bg(colors::accent_dim())
        .px_2()
        .rounded(px(4.))
        .font_weight(FontWeight::MEDIUM)
        .child(tab.session.format.short_label());
    let title = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_xs()
                .child(format)
                .child(div().text_color(colors::text_muted()).child(source_type)),
        )
        .child(
            div()
                .text_size(px(23.))
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(tab.title.clone()),
        );
    let timing = services.clone();
    let inspect = services.clone();
    div()
        .flex()
        .items_center()
        .gap_3()
        .child(title)
        .when(!tiny, |el| {
            el.child(
                Button::new("overview-timing")
                    .small()
                    .outline()
                    .icon(IconName::ChartGantt)
                    .label("Examine timing")
                    .on_click(move |_, w, cx| open_view(&timing, AnalysisView::Timing, w, cx)),
            )
        })
        .child(
            Button::new("overview-stream")
                .small()
                .primary()
                .icon(IconName::Binary)
                .label("Inspect bytes")
                .on_click(move |_, w, cx| open_view(&inspect, AnalysisView::Bitstream, w, cx)),
        )
}

fn metrics(model: &OverviewProjection<'_>, tiny: bool) -> Div {
    let summary = model.summary;
    let (label, span) = match model.clock {
        OverviewClock::DecodeMillis(ms) => ("DTS span", duration(ms)),
        OverviewClock::PresentationMicros(us) if us % 1000 == 0 => {
            ("PTS span", duration(us / 1000))
        }
        OverviewClock::PresentationMicros(us) => ("PTS span", analyzer_app::format_micros(us)),
        OverviewClock::TrackLocal => ("Time base", "Per track".into()),
        OverviewClock::Unavailable => ("Media clock", "—".into()),
    };
    card()
        .flex_row()
        .items_center()
        .p_4()
        .gap_3()
        .child(MetricCard::new(label, span))
        .child(MetricCard::new("Indexed size", bytes(summary.total_bytes)))
        .child(MetricCard::new(
            "Frame records",
            summary.frame_count.to_string(),
        ))
        .when(!tiny, |el| {
            el.child(MetricCard::new(
                "Keyframes",
                summary.keyframe_count.to_string(),
            ))
            .child(MetricCard::new("Packets", summary.packet_count.to_string()))
        })
}

fn record_group(services: &AppServices, group: &analyzer_app::OverviewList) -> Div {
    let icon = match group.list {
        ListViewTab::Transport => IconName::Radio,
        ListViewTab::Signaling => IconName::FileCode,
        _ => IconName::Layers,
    };
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .child(Icon::new(icon).small().text_color(colors::text_muted()))
        .child(
            div()
                .text_xs()
                .min_w_0()
                .flex_1()
                .text_color(colors::text_secondary())
                .child(group.caption.clone()),
        )
        .when_some(group.action.as_ref(), |row, action| {
            let command = action.command.clone();
            let target = services.clone();
            row.child(
                Button::new(action.label.clone())
                    .ghost()
                    .xsmall()
                    .flex_none()
                    .label(action.label.clone())
                    .icon(IconName::ArrowRight)
                    .on_click(move |_, w, cx| target.dispatch(command.clone(), Some(w), cx)),
            )
        })
}

fn track_list(services: &AppServices, model: &OverviewProjection<'_>) -> Div {
    card()
        .flex_none()
        .child(card_title("Tracks & layers"))
        .children(model.tracks.iter().map(|item| track_row(services, item)))
        .children(
            model
                .lists
                .iter()
                .map(|group| record_group(services, group)),
        )
}

fn current_frame(services: &AppServices, cx: &App) -> Option<Div> {
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let session = &tab.session;
    let frame = session.frame(tab.selection.selected_frame?)?;
    let (label, view) = match tab.stage_data {
        StageDataKind::Video { .. } => ("Inspect picture", AnalysisView::Video),
        StageDataKind::Audio { .. } => ("Inspect audio", AnalysisView::Audio),
        _ => ("Inspect selection", AnalysisView::Bitstream),
    };
    let target = services.clone();
    let open = Button::new("overview-current")
        .xsmall()
        .ghost()
        .label(label)
        .icon(IconName::ArrowUpRight)
        .on_click(move |_, w, cx| open_view(&target, view, w, cx));
    let p = analyzer_app::TimingPoint::new(session, frame.id)?;
    let timing = match (p.pts, p.dts) {
        (Some(pts), Some(dts)) => format!(
            "PTS {}    DTS {}",
            analyzer_app::format_micros(pts),
            analyzer_app::format_micros(dts)
        ),
        (Some(pts), _) => format!("PTS {}", analyzer_app::format_micros(pts)),
        _ => "No media timestamp".into(),
    };
    let info = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(heading(format!(
            "{}   ·   {}",
            frame.codec.short_name(),
            analyzer_app::frame_badge(session, frame)
        )))
        .child(
            div()
                .text_xs()
                .text_color(colors::text_secondary())
                .child(timing),
        )
        .child(
            div()
                .text_xs()
                .text_color(colors::text_muted())
                .child(bytes(session.frame_byte_len(frame.id))),
        );
    let row = div()
        .flex()
        .items_center()
        .p_3()
        .gap_3()
        .when_some(store.active_render_image(), |row, image| {
            row.child(
                img(image)
                    .object_fit(ObjectFit::Contain)
                    .flex_none()
                    .w(px(150.))
                    .h(px(84.))
                    .rounded(px(4.))
                    .bg(colors::bg_canvas()),
            )
        })
        .child(info);
    Some(
        card()
            .child(card_title(format!("Current frame   #{}", frame.id.0)).child(open))
            .child(row),
    )
}

pub(crate) fn render(
    services: &AppServices,
    window: &Window,
    cx: &App,
) -> impl IntoElement + use<> {
    let tab = services.engine.read(cx).active_tab();
    let model = tab.overview();
    let width = window.viewport_size().width / crate::design::current().text_size.factor();
    let narrow = width < px(845.);
    let tiny = width < px(660.);
    let column = || {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .min_w_0()
            .when(!narrow, |el| el.flex_1())
    };
    let columns = div()
        .flex()
        .gap_4()
        .when(narrow, |el| el.flex_col())
        .child(column().child(track_list(services, &model)))
        .child(
            column()
                .child(diagnostics(services, tab, &model).flex_none())
                .children(current_frame(services, cx)),
        );
    let panel = div()
        .w_full()
        .max_w(px(1280.))
        .flex()
        .flex_col()
        .gap_4()
        .child(source_header(services, tab, &model, tiny))
        .child(metrics(&model, tiny))
        .child(columns);
    div()
        .id(("source-overview", tab.id.0 as usize))
        .size_full()
        .overflow_y_scroll()
        .child(
            div()
                .w_full()
                .flex()
                .justify_center()
                .p_6()
                .when(narrow, |el| el.p_3())
                .child(panel),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_unavailable_duration_is_distinct_from_a_valid_timestamp() {
        assert_eq!(duration(0), "00:00:00.000");
        assert_eq!(duration(-1), "—");
        assert_eq!(duration(3_605_123), "01:00:05.123");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1024), "1.00 KiB");
    }
}
