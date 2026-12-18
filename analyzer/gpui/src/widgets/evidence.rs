//! Evidence links reuse the session's validated destinations. Each is a
//! single history step even when the destination crosses multiple layers.
use crate::{
    components::{action, primary},
    design::{colors, metrics},
    stores::AppServices,
};
use analyzer_app::{AnalysisView, AppCommand, SessionState};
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
            "NAL 单元被截断",
            format!(
                "长度字段声明 {declared} B，实际仅有 {present} B，缺少 {} B。",
                declared - present as u64
            ),
        );
    }
    let title = match issue.code.as_str() {
        "DTS_ROLLBACK" => "解码时间回退",
        "PTS_DISCONTINUITY" => "呈现时间不连续",
        "CORRUPTED_FRAME" => "帧数据损坏",
        "LONG_GOP" => "关键帧间隔过长",
        "MISSING_DECODER_CONFIG" => "缺少解码配置或独立解码起点",
        "MISSING_REFERENCE" => "缺失参考画面",
        "RTP_SEQ_GAP" => "RTP 序号不连续",
        "RTP_OUT_OF_ORDER" => "RTP 包乱序",
        "RTP_DUP_SEQ" => "RTP 重复包",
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
            format!(
                "同轨记录 #{} 为 {}，当前为 {}，回退 {}。",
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
                    AppCommand::TraceFrame { http: false, .. } => {
                        (primary(id).icon(IconName::Binary), "核对原始字段".into())
                    }
                    AppCommand::TraceFrame { http: true, .. } => (
                        action(id).outline().icon(IconName::Network),
                        "核对 HTTP 来源".into(),
                    ),
                    AppCommand::TraceDecodeTime(_)
                    | AppCommand::OpenInView {
                        view: AnalysisView::Timing,
                        ..
                    } => (
                        action(id).outline().icon(IconName::ChartGantt),
                        "核对时间顺序".into(),
                    ),
                    AppCommand::OpenInView {
                        view: AnalysisView::Video,
                        anchor: EntityAnchor::Frame(key),
                    } => (
                        action(id).outline().icon(IconName::SkipForward),
                        format!("下一关键帧 #{}", key.0),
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
            format!("#{} 是同轨道的下一个独立解码候选点。", next.0)
        } else {
            format!(
                "{} 有错误传播风险。可从关键帧 #{} 检查恢复情况。",
                affected.join("、"),
                next.0
            )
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
