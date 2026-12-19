//! Evidence links reuse the session's validated destinations. Each is a
//! single history step even when the destination crosses multiple layers.
use std::borrow::Cow;

use crate::{
    components::{action, primary},
    design::{colors, metrics},
    stores::AppServices,
};
use analyzer_app::{AnalysisView, AppCommand, OverviewIssueGroup, SessionState};
use analyzer_core::{DiagnosticSeverity, EntityAnchor, FrameId};
use gpui::{Div, ParentElement as _, Styled as _, assets::IconName, div, px};
use rust_i18n::t;

/// The diagnostics list and the summary share the same indexed evidence.
/// Never derive sizes, frame IDs or timestamps from the parser's error text.
pub fn describe<'a>(
    session: &analyzer_core::AnalysisSession,
    issue: &'a analyzer_core::DiagnosticIssue,
) -> (Cow<'a, str>, String) {
    if issue.code == "CORRUPTED_FRAME"
        && let Some((declared, present)) = issue
            .frame_id
            .and_then(|id| session.truncated_nalu_size(id))
    {
        return (
            t!("evidence_nal"),
            t!(
                "evidence_nal_help",
                declared = declared,
                available = present,
                missing = declared - present as u64
            )
            .into_owned(),
        );
    }
    if issue.code == "LONG_GOP" {
        return match issue.severity {
            DiagnosticSeverity::Info => {
                let detail = match (issue.measured_ms, issue.threshold_ms) {
                    (Some(gop), Some(threshold)) => t!(
                        "evidence_interval_note_help",
                        measured = gop,
                        threshold = threshold
                    )
                    .into_owned(),
                    _ => issue.detail.clone(),
                };
                (t!("evidence_interval_note"), detail)
            }
            DiagnosticSeverity::Warning | DiagnosticSeverity::Error => {
                let detail = match (issue.measured_ms, issue.threshold_ms) {
                    (Some(gop), Some(threshold)) => t!(
                        "evidence_interval_delivery_help",
                        measured = gop,
                        threshold = threshold
                    )
                    .into_owned(),
                    _ => issue.detail.clone(),
                };
                (t!("evidence_interval_delivery"), detail)
            }
        };
    }
    let title = match issue.code.as_str() {
        "DTS_ROLLBACK" => t!("evidence_dts"),
        "PTS_DISCONTINUITY" => t!("evidence_pts"),
        "CORRUPTED_FRAME" => t!("evidence_damaged"),
        "MISSING_DECODER_CONFIG" => t!("evidence_no_config"),
        "MISSING_REFERENCE" => t!("evidence_no_ref"),
        "AV_SYNC_DRIFT" => t!("evidence_av_drift"),
        "RTP_SEQ_GAP" => t!("evidence_sequence"),
        "RTP_OUT_OF_ORDER" => t!("evidence_out_of_order"),
        "RTP_DUP_SEQ" => t!("evidence_duplicate"),
        _ => issue.title.as_str().into(),
    };
    if issue.code == "DTS_ROLLBACK"
        && let Some(frame) = issue.frame_id.and_then(|id| session.frame(id))
        && let Some(prev) = analyzer_app::previous_media(session, frame.id)
        && let Some(then) = prev.dts
        && let Some(now) =
            analyzer_app::TimingPoint::new(session, frame.id).and_then(|point| point.dts)
        && then > now
    {
        use analyzer_app::format_micros as ms;
        return (
            title,
            t!(
                "evidence_regression",
                record = prev.id.0,
                previous = ms(then),
                current = ms(now),
                delta = ms(then.saturating_sub(now))
            )
            .into_owned(),
        );
    }
    (title, issue.detail.clone())
}

fn format_ms_range(min_ms: Option<i64>, max_ms: Option<i64>) -> Option<String> {
    match (min_ms, max_ms) {
        (Some(min), Some(max)) if min == max => Some(format!("{max} ms")),
        (Some(min), Some(max)) => Some(format!("{min}–{max} ms")),
        _ => None,
    }
}

pub fn describe_group(
    session: &analyzer_core::AnalysisSession,
    item: &OverviewIssueGroup,
) -> (String, String, String) {
    let group = &item.group;
    let worst_pos = group
        .worst_frame_id
        .map(|id| t!("status_frame", frame = id.0).into_owned())
        .or_else(|| {
            group
                .worst_packet_id
                .map(|id| t!("status_packet", packet = id.0).into_owned())
        })
        .unwrap_or_else(|| t!("stage_source").into_owned());
    if group.count <= 1 {
        let (title, detail) = session
            .diagnostics
            .get(group.worst_issue_id.0 as usize)
            .map(|issue| {
                let (t, d) = describe(session, issue);
                (t.into_owned(), d)
            })
            .unwrap_or_else(|| (group.title.clone(), group.summary.clone()));
        return (title, detail, worst_pos);
    }

    let title = match (group.code.as_str(), group.severity) {
        ("LONG_GOP", DiagnosticSeverity::Info) => t!("evidence_interval_note_group"),
        ("LONG_GOP", DiagnosticSeverity::Warning) => t!("evidence_interval_delivery"),
        ("CORRUPTED_FRAME", _) => t!("evidence_damaged"),
        ("DTS_ROLLBACK", _) => t!("evidence_dts"),
        ("PTS_DISCONTINUITY", _) => t!("evidence_pts"),
        ("MISSING_DECODER_CONFIG", _) => t!("evidence_no_config"),
        ("MISSING_REFERENCE", _) => t!("evidence_no_ref"),
        ("AV_SYNC_DRIFT", _) => t!("evidence_av_drift"),
        ("RTP_SEQ_GAP", _) => t!("evidence_sequence"),
        ("RTP_OUT_OF_ORDER", _) => t!("evidence_out_of_order"),
        ("RTP_DUP_SEQ", _) => t!("evidence_duplicate"),
        _ => group.title.as_str().into(),
    };

    let mut parts = Vec::new();
    if let Some(track_id) = group.track_id {
        parts.push(t!("evidence_group_track", track = track_id.0).into_owned());
    }
    parts.push(t!("evidence_group_count", count = group.count).into_owned());
    if let Some(range) = format_ms_range(group.min_measured_ms, group.max_measured_ms) {
        match (group.code.as_str(), group.severity, group.threshold_ms) {
            ("LONG_GOP", DiagnosticSeverity::Info, Some(threshold)) => {
                parts.push(
                    t!(
                        "evidence_group_range_ref",
                        range = range,
                        threshold = threshold
                    )
                    .into_owned(),
                );
            }
            ("LONG_GOP", DiagnosticSeverity::Warning, Some(threshold)) => {
                parts.push(
                    t!(
                        "evidence_group_range_target",
                        range = range,
                        threshold = threshold
                    )
                    .into_owned(),
                );
            }
            (_, _, Some(threshold)) => {
                parts.push(
                    t!(
                        "evidence_group_range_threshold",
                        range = range,
                        threshold = threshold
                    )
                    .into_owned(),
                );
            }
            _ => parts.push(range),
        }
    } else if let Some(threshold) = group.threshold_ms {
        parts.push(t!("evidence_group_threshold", threshold = threshold).into_owned());
    }
    let worst = match group.worst_timestamp_ms {
        Some(ts) => t!(
            "evidence_group_worst_at",
            location = worst_pos,
            timestamp = ts
        )
        .into_owned(),
        None => t!("evidence_group_worst", location = worst_pos).into_owned(),
    };
    parts.push(worst);

    let mut detail = parts.join(" · ");
    match (group.code.as_str(), group.severity) {
        ("LONG_GOP", DiagnosticSeverity::Info) => {
            detail.push_str(&t!("evidence_interval_note_suffix"));
        }
        ("LONG_GOP", DiagnosticSeverity::Warning) => {
            detail.push_str(&t!("evidence_interval_delivery_suffix"));
        }
        _ => {}
    }

    let badge = if group.worst_frame_id.is_some() || group.worst_packet_id.is_some() {
        t!(
            "evidence_group_badge",
            count = group.count,
            location = worst_pos
        )
        .into_owned()
    } else {
        t!("evidence_group_badge_plain", count = group.count).into_owned()
    };
    (title.into_owned(), detail, badge)
}

pub fn frame_actions(services: &AppServices, tab: &SessionState, frame: FrameId) -> Div {
    div().flex().flex_wrap().items_center().gap_2().children(
        tab.evidence_actions(frame)
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                let svc = services.clone();
                let id = (
                    gpui::SharedString::from(format!("frame-{}-evidence", frame.0)),
                    index,
                );
                let (button, title) = match item.command {
                    AppCommand::TraceFrame { http: false, .. } => (
                        primary(id).icon(IconName::Binary),
                        t!("evidence_fields").into(),
                    ),
                    AppCommand::TraceFrame { http: true, .. } => (
                        action(id).outline().icon(IconName::Network),
                        t!("evidence_http").into(),
                    ),
                    AppCommand::TraceDecodeTime(_)
                    | AppCommand::OpenInView {
                        view: AnalysisView::Timing,
                        ..
                    } => (
                        action(id).outline().icon(IconName::ChartGantt),
                        t!("evidence_order").into(),
                    ),
                    AppCommand::OpenInView {
                        view: AnalysisView::Video,
                        anchor: EntityAnchor::Frame(key),
                    } => (
                        action(id).outline().icon(IconName::SkipForward),
                        t!("evidence_keyframe", frame = key.0).into_owned(),
                    ),
                    _ => (action(id).outline(), item.label),
                };
                button
                    .label(title)
                    .on_click(move |_, w, cx| svc.dispatch(item.command.clone(), Some(w), cx))
            }),
    )
}

pub fn frame_issue(services: &AppServices, tab: &SessionState, frame: FrameId) -> Div {
    let mut block = div()
        .w_full()
        .px_2()
        .pt_1()
        .flex()
        .flex_col()
        .gap_2()
        .child(frame_actions(services, tab, frame));
    if let Some(record) = tab.session.frame(frame)
        && record.is_corrupted
        && let Some(next) = tab.session.next_clean_keyframe(frame)
    {
        let ids = tab.session.track_frames(record.track_id);
        let start = ids.partition_point(|id| *id <= frame);
        let end = ids.partition_point(|id| *id < next);
        let affected = (start..end)
            .take(4)
            .filter_map(|i| tab.session.frame(ids[i]))
            .filter(|f| f.is_error_propagated)
            .map(|f| format!("#{}", f.id.0))
            .collect::<Vec<_>>();
        let msg = if affected.is_empty() {
            t!("evidence_keyframe_help", frame = next.0).into_owned()
        } else {
            t!(
                "evidence_propagation",
                range = affected.join("、"),
                frame = next.0
            )
            .into_owned()
        };
        block = block.child(
            div()
                .text_size(metrics().small)
                .text_color(colors::text_secondary())
                .pt(px(2.))
                .child(msg),
        );
    }
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{
        AnalysisSession, ByteSource, DoctorConfig, DoctorProfile, FrameKind, InputFormat,
        MediaFrame, SessionBuilder, SessionOrigin, TrackId, demo, ingest,
    };

    fn long_gop_session() -> (AnalysisSession, usize) {
        let demo =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let key = demo
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .clone();
        let video_track = demo.track(key.track_id).unwrap().clone();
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
            idx
        };
        let mut ts = 0i64;
        let mut last_key = 0usize;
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
            last_key = push(ts, FrameKind::VideoKey, false);
        }
        let source = ByteSource::from_bytes("long-gop.flv", Vec::new().into());
        (
            SessionBuilder::new(InputFormat::Flv, SessionOrigin::Recording).finish(source, draft),
            last_key,
        )
    }

    #[test]
    fn describes_long_gop_differently_for_recording_vs_delivery_target() {
        let (recording, last_key) = long_gop_session();
        let tab = SessionState::new(
            analyzer_app::SessionId(1),
            "rec".into(),
            None,
            false,
            recording.clone(),
        )
        .0;
        let model = tab.overview();
        let (title, detail, badge) = describe_group(&tab.session, &model.issue_groups[0]);
        assert!(title.contains("Seekability note"), "{title}");
        assert!(detail.contains("4033–8333 ms"), "{detail}");
        assert!(detail.contains("ref 4000 ms"), "{detail}");
        assert!(detail.contains("seek cost"), "{detail}");
        assert!(!detail.to_ascii_lowercase().contains("corrupt"), "{detail}");
        assert_eq!(badge, format!("65× · Frame #{last_key}"));

        let (single_title, single_detail) = describe(&tab.session, &tab.session.diagnostics[0]);
        assert_eq!(single_title, "Long keyframe interval");
        assert!(single_detail.contains("reference"), "{single_detail}");
        assert!(
            !single_detail.to_ascii_lowercase().contains("corrupt"),
            "{single_detail}"
        );

        let strict = recording.reanalyze(
            DoctorConfig::for_profile(DoctorProfile::LiveDelivery).with_max_gop_ms(2_000),
        );
        let strict_tab = SessionState::new(
            analyzer_app::SessionId(2),
            "live".into(),
            None,
            false,
            strict,
        )
        .0;
        let strict_model = strict_tab.overview();
        let (live_title, live_detail, _) =
            describe_group(&strict_tab.session, &strict_model.issue_groups[0]);
        assert_eq!(live_title, "Keyframe interval exceeds delivery target");
        assert!(live_detail.contains("target ≤ 2000 ms"), "{live_detail}");
        assert!(live_detail.contains("live join"), "{live_detail}");
    }
}
