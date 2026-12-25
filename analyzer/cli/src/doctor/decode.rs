//! Sequential provider cursors are local to this bounded check. Missing
//! support, replay limits and failed decode attempts have distinct outcomes.
use analyzer_core::{
    AnalysisSession, DiagnosticId, DiagnosticIssue, DiagnosticSeverity, FrameId, FrameKind,
    MediaFrame, SnapshotVec, presentation::ActionKind,
};
use analyzer_playback::{
    AudioDecoder, AudioPurpose, DecodeError, DecodeState, FrameError, VideoCursor, VideoProbes,
};
use serde_json::json;
use yams_diagnostics::Diagnostic;

use super::{DecodeCoverage, Request};
use crate::{
    ProbeError,
    catalog::{Availability, decode_status},
    selection::Clock,
};

enum Outcome {
    Ready,
    Unavailable(Availability, Option<FrameError>),
    Failed {
        code: &'static str,
        stage: &'static str,
        at: FrameId,
        reason: &'static str,
    },
}

fn failure(error: FrameError) -> Outcome {
    if error.is_replay_limit() {
        return Outcome::Unavailable(Availability::BudgetExceeded, Some(error));
    }
    if error.unavailable_codec().is_some() {
        return Outcome::Unavailable(Availability::NotImplemented, Some(error));
    }
    Outcome::Failed {
        code: "DECODE_FAILED",
        stage: error.stage(),
        at: error.frame_id(),
        reason: error.diagnostic_or("decode.failed").code(),
    }
}

fn video(
    cursor: &mut VideoCursor,
    s: &AnalysisSession,
    f: &MediaFrame,
    probes: Option<VideoProbes>,
) -> Outcome {
    let graph = s.presentation();
    let has_picture = graph
        .actions_for_record(f.id)
        .any(|a| matches!(a.kind, ActionKind::Reconstruct(_)));
    // Only region decoders expose slot usage for hidden reconstructions.
    // An intra-only picture has no references to verify.
    if has_picture && probes == Some(VideoProbes::Regions) {
        match cursor.scan_pictures(s, f.id, || false) {
            Some(Ok(uses))
                if analyzer_runtime::reference_scan::verified_picture_uses(s, f.id, &uses) =>
            {
                if f.is_corrupted || f.is_error_propagated {
                    return Outcome::Failed {
                        code: "DECODE_DAMAGED",
                        stage: "picture",
                        at: f.id,
                        reason: "corrupted",
                    };
                }
                if !graph.actions_for_record(f.id).any(|a| {
                    matches!(
                        a.kind,
                        ActionKind::ShowExisting { .. } | ActionKind::Unresolved(_)
                    )
                }) {
                    return Outcome::Ready;
                }
            }
            Some(Err(error)) => return failure(error),
            Some(Ok(_)) => {
                return Outcome::Unavailable(Availability::UnverifiedReconstruction, None);
            }
            None => return Outcome::Unavailable(Availability::NotImplemented, None),
        }
    }
    match cursor.decode_cancellable(s, f.id, || false) {
        DecodeState::Ready(_) => Outcome::Ready,
        DecodeState::CorruptedBestEffort { reason, .. } => Outcome::Failed {
            code: "DECODE_DAMAGED",
            stage: reason.stage(),
            at: reason.frame_id(),
            reason: reason.diagnostic_or("decode.damaged").code(),
        },
        DecodeState::Undecodable { missing_prereq, .. } => failure(missing_prereq),
    }
}

fn audio(cursor: &mut impl AudioDecoder, s: &AnalysisSession, id: FrameId) -> Outcome {
    match cursor.decode_request(s, id, AudioPurpose::Verify, &mut || false) {
        Ok(pcm) if !pcm.gaps.is_empty() || pcm.samples.is_empty() => Outcome::Failed {
            code: "DECODE_AUDIO_GAP",
            stage: "pcm",
            at: id,
            reason: "missing_samples",
        },
        Ok(_) => Outcome::Ready,
        Err(DecodeError::DecoderFailed(error)) => failure(error),
        Err(DecodeError::UnsupportedTrack(error)) => {
            Outcome::Unavailable(Availability::UnsupportedConfiguration, Some(error))
        }
        Err(DecodeError::Cancelled) => Outcome::Unavailable(Availability::Cancelled, None),
        Err(DecodeError::FrameNotFound(_)) => {
            Outcome::Unavailable(Availability::MissingPrerequisite, None)
        }
    }
}

pub(super) fn check(
    request: &Request,
    s: &AnalysisSession,
    diagnostics: &mut SnapshotVec<DiagnosticIssue>,
) -> Result<DecodeCoverage, ProbeError> {
    let mut out = DecodeCoverage::default();
    let playback = analyzer_decode::playback();
    let mut video_cursor = playback.video();
    let mut audio_cursor = playback.audio();
    let mut local = s.diagnostics.len();
    let limit = request.decode_limit.unwrap_or(32) as usize;
    for f in s.frames.iter().filter(|f| {
        matches!(
            f.kind,
            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
        ) && request.selection.matches(s, f)
            && s.presentation().continuation_of(f).is_none()
    }) {
        out.selected += 1;
        if out.selected > limit {
            out.budget_exceeded += 1;
            out.next_record.get_or_insert(f.id);
            continue;
        }
        let support = decode_status(s, f);
        let outcome = if support != Availability::Available {
            Outcome::Unavailable(support, None)
        } else if f.kind == FrameKind::Audio {
            audio(&mut audio_cursor, s, f.id)
        } else {
            video(&mut video_cursor, s, f, playback.video_probes(s, f.id))
        };
        match outcome {
            Outcome::Ready => out.checked += 1,
            Outcome::Unavailable(reason, source) => {
                out.unavailable += 1;
                let mut event = json!({"record":f.id,"track":f.track_id,"status":"unavailable","reason":reason});
                if let Some(error) = source {
                    event["failed_record"] = json!(error.frame_id());
                    event["stage"] = json!(error.stage());
                    event["cause"] = json!(error.diagnostic_or("decode.unavailable").code());
                }
                out.exceptions.push(event);
            }
            Outcome::Failed {
                code,
                stage,
                at,
                reason,
            } => {
                out.checked += 1;
                out.failed += 1;
                let id = DiagnosticId(
                    u32::try_from(local)
                        .map_err(|_| ProbeError::Unavailable("issue ID space exhausted"))?,
                );
                local += 1;
                out.exceptions.push(
                    json!({"record":f.id,"track":f.track_id,"status":"failed","issue":id,
                    "failed_record":at,"stage":stage,"reason":reason}),
                );
                diagnostics.push(DiagnosticIssue {
                    id,
                    code: code.into(),
                    severity: DiagnosticSeverity::Error,
                    title: format!("Incomplete decode of record #{}", f.id.0),
                    detail: format!("Record #{} at {stage} ({reason})", at.0),
                    frame_id: Some(f.id),
                    packet_id: f.packet_ids.first().copied(),
                    timestamp_ms: Clock::Pts.read(s, f).map(|us| us / 1000),
                    measured_ms: None,
                    threshold_ms: None,
                });
            }
        }
    }
    if out.selected == 0 {
        return Err(ProbeError::Unavailable(
            "no decodable media records in this selection",
        ));
    }
    Ok(out)
}
