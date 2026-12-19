//! Evidence links reuse the session's validated destinations. Each is a
//! single history step even when the destination crosses multiple layers.
use crate::{
    components::{action, primary},
    design::{colors, metrics},
    stores::AppServices,
};
use analyzer_app::{AnalysisView, AppCommand, SessionState, tr};
use analyzer_core::{EntityAnchor, FrameId};
use gpui::{Div, ParentElement as _, Styled as _, assets::IconName, div, px};

/// The diagnostics list and the summary share the same indexed evidence.
/// Never derive sizes, frame IDs or timestamps from the parser's error text.
pub fn describe<'a>(
    session: &analyzer_core::AnalysisSession,
    issue: &'a analyzer_core::DiagnosticIssue,
) -> (&'a str, String) {
    if issue.code == "CORRUPTED_FRAME"
        && let Some((declared, present)) = issue
            .frame_id
            .and_then(|id| session.truncated_nalu_size(id))
    {
        return (
            tr!(evidence_nal),
            tr!(
                evidence_nal_help,
                declared,
                present,
                declared - present as u64
            ),
        );
    }
    let title = match issue.code.as_str() {
        "DTS_ROLLBACK" => tr!(evidence_dts),
        "PTS_DISCONTINUITY" => tr!(evidence_pts),
        "CORRUPTED_FRAME" => tr!(evidence_damaged),
        "LONG_GOP" => tr!(evidence_interval),
        "MISSING_DECODER_CONFIG" => tr!(evidence_no_config),
        "MISSING_REFERENCE" => tr!(evidence_no_ref),
        "RTP_SEQ_GAP" => tr!(evidence_sequence),
        "RTP_OUT_OF_ORDER" => tr!(evidence_out_of_order),
        "RTP_DUP_SEQ" => tr!(evidence_duplicate),
        _ => issue.title.as_str(),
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
            tr!(
                evidence_regression,
                prev.id.0,
                ms(then),
                ms(now),
                ms(then.saturating_sub(now))
            ),
        );
    }
    (title, issue.detail.clone())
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
                        tr!(evidence_fields).into(),
                    ),
                    AppCommand::TraceFrame { http: true, .. } => (
                        action(id).outline().icon(IconName::Network),
                        tr!(evidence_http).into(),
                    ),
                    AppCommand::TraceDecodeTime(_)
                    | AppCommand::OpenInView {
                        view: AnalysisView::Timing,
                        ..
                    } => (
                        action(id).outline().icon(IconName::ChartGantt),
                        tr!(evidence_order).into(),
                    ),
                    AppCommand::OpenInView {
                        view: AnalysisView::Video,
                        anchor: EntityAnchor::Frame(key),
                    } => (
                        action(id).outline().icon(IconName::SkipForward),
                        tr!(evidence_keyframe, key.0),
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
            tr!(evidence_keyframe_help, next.0)
        } else {
            tr!(evidence_propagation, affected.join("、"), next.0)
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
