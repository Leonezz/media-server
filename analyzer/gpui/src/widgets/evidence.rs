//! Evidence links reuse the session's validated destinations. Each is a
//! single history step even when the destination crosses multiple layers.
use std::borrow::Cow;

use crate::{
    components::{action, primary},
    design::{colors, metrics},
    stores::AppServices,
};
use analyzer_app::{AnalysisView, AppCommand, OverviewIssueGroup, SessionState};
use analyzer_core::{EntityAnchor, FrameId};
use gpui::{Div, ParentElement as _, Styled as _, assets::IconName, div, px};
use rust_i18n::t;

/// The diagnostics list and the summary share the same indexed evidence.
/// Never derive sizes, frame IDs or timestamps from the parser's error text.
pub fn describe<'a>(
    session: &analyzer_core::AnalysisSession,
    issue: &'a analyzer_core::DiagnosticIssue,
) -> (Cow<'a, str>, String) {
    if issue.code == "CORRUPTED_FRAME"
        && let Some((declared, present)) =
            issue.frame_id.and_then(|id| session.truncated_length(id))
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
    let scope_label = item
        .track_label
        .clone()
        .or_else(|| {
            group
                .track_id
                .map(|id| t!("evidence_group_track", track = id.0).into_owned())
        })
        .or_else(|| group.stream_label.clone());
    if group.count <= 1 {
        let (title, mut detail) = session
            .diagnostics
            .get(group.worst_issue_id.0 as usize)
            .map(|issue| {
                let (t, d) = describe(session, issue);
                (t.into_owned(), d)
            })
            .unwrap_or_else(|| (group.title.clone(), group.summary.clone()));
        if let Some(scope) = scope_label {
            detail = format!("{scope} · {detail}");
        }
        return (title, detail, worst_pos);
    }

    let title = match group.code.as_str() {
        "CORRUPTED_FRAME" => t!("evidence_damaged"),
        "DTS_ROLLBACK" => t!("evidence_dts"),
        "PTS_DISCONTINUITY" => t!("evidence_pts"),
        "MISSING_DECODER_CONFIG" => t!("evidence_no_config"),
        "MISSING_REFERENCE" => t!("evidence_no_ref"),
        "AV_SYNC_DRIFT" => t!("evidence_av_drift"),
        "RTP_SEQ_GAP" => t!("evidence_sequence"),
        "RTP_OUT_OF_ORDER" => t!("evidence_out_of_order"),
        "RTP_DUP_SEQ" => t!("evidence_duplicate"),
        _ => group.title.as_str().into(),
    };

    let mut parts = Vec::new();
    if let Some(scope) = scope_label {
        parts.push(scope);
    }
    parts.push(t!("evidence_group_count", count = group.count).into_owned());
    if let Some(range) =
        analyzer_core::format_duration_range_ms(group.min_measured_ms, group.max_measured_ms)
    {
        if let Some(threshold) = group.threshold_ms {
            parts.push(
                t!(
                    "evidence_group_range_threshold",
                    range = range,
                    threshold = threshold
                )
                .into_owned(),
            );
        } else {
            parts.push(range);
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
    (title.into_owned(), parts.join(" · "), badge)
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
    use analyzer_inputs::{
        ByteSource, FrameKind, MediaFrame, SessionBuilder, SessionOrigin, TrackId, demo, ingest,
    };

    #[test]
    fn describes_grouped_pts_discontinuity_and_single_dts_rollback() {
        let demo =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let key = demo
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .clone();
        let mut track = demo.track(key.track_id).unwrap().clone();
        track.label = "Video H.264".into();
        let mut draft = ingest::IngestDraft {
            tracks: vec![track],
            ..Default::default()
        };
        let mut push = |ts: i64, kind: FrameKind| {
            let idx = draft.frames.len();
            draft.frames.push(MediaFrame {
                id: FrameId(idx as u32),
                index: idx,
                track_id: TrackId(0),
                dts_ms: ts,
                pts_ms: ts,
                kind,
                is_corrupted: false,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                ..key.clone()
            });
            idx
        };
        push(0, FrameKind::VideoKey);
        push(400, FrameKind::VideoDelta);
        let worst_pts = push(1_200, FrameKind::VideoDelta);
        let rollback = push(1_150, FrameKind::VideoDelta);

        let session = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording)
            .finish(
                ByteSource::from_bytes("mixed.flv", Vec::new().into()),
                draft,
            )
            .unwrap();
        let tab = SessionState::new(
            analyzer_app::SessionId(1),
            "mixed".into(),
            None,
            false,
            session,
        )
        .0;
        let model = tab.overview();
        assert_eq!(model.issue_groups.len(), 2);

        let (dts_title, dts_detail, dts_badge) =
            describe_group(&tab.session, &model.issue_groups[0]);
        assert_eq!(dts_title, "Decode time regression");
        assert!(dts_detail.contains("Video H.264"), "{dts_detail}");
        assert_eq!(dts_badge, format!("Frame #{rollback}"));

        let (pts_title, pts_detail, pts_badge) =
            describe_group(&tab.session, &model.issue_groups[1]);
        assert_eq!(pts_title, "Presentation discontinuity");
        assert!(pts_detail.contains("Video H.264"), "{pts_detail}");
        assert!(pts_detail.contains("2 occurrences"), "{pts_detail}");
        assert!(pts_detail.contains("400–800 ms"), "{pts_detail}");
        assert!(pts_detail.contains("threshold 250 ms"), "{pts_detail}");
        assert_eq!(pts_badge, format!("2× · Frame #{worst_pts}"));
    }
}
