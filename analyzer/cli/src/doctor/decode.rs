//! Sequential provider cursors are local to this bounded check. Missing
//! support, replay limits and failed decode attempts have distinct outcomes.
use analyzer_core::{
    AnalysisSession, DiagnosticId, DiagnosticIssue, DiagnosticSeverity, FrameId, FrameKind,
    MediaFrame, SnapshotVec,
    presentation::{ActionKind, DecodeActionId, PictureOutput},
};
use analyzer_playback::{
    AudioDecoder, AudioPurpose, DecodeError, DecodeState, FrameError, PictureHashCheck,
    VideoCursor, VideoProbes, VideoSelection,
};
use serde_json::json;
use yams_diagnostics::Diagnostic;

use super::{DecodeCoverage, Request};
use crate::{
    ProbeError,
    catalog::{Availability, action_decode_status},
    selection::Clock,
};

enum Failure {
    Decode,
    Damaged,
    AudioGap,
    HashMismatch,
    HashInvalid,
}

impl Failure {
    fn code(&self) -> &'static str {
        match self {
            Self::Decode => "DECODE_FAILED",
            Self::Damaged => "DECODE_DAMAGED",
            Self::AudioGap => "DECODE_AUDIO_GAP",
            Self::HashMismatch => "PICTURE_HASH_MISMATCH",
            Self::HashInvalid => "PICTURE_HASH_INVALID",
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Decode | Self::Damaged | Self::AudioGap => "Incomplete decode",
            Self::HashMismatch => "Decoded picture hash mismatch",
            Self::HashInvalid => "Invalid decoded picture hash declaration",
        }
    }
}

/// An explicit redisplay can have its own suffix, separate from the
/// producer's and from any implicit output released by the same action.
fn identify(
    s: &AnalysisSession,
    f: &MediaFrame,
    action: Option<DecodeActionId>,
    event: &mut serde_json::Value,
) -> Option<i64> {
    let Some(id) = action else {
        return Clock::Pts.read(s, f);
    };
    let graph = s.presentation();
    let action = graph.action(id)?;
    let display = match action.kind {
        ActionKind::Reconstruct(picture) => {
            event["picture"] = json!(picture);
            graph.reconstruction_display(picture)?.id
        }
        ActionKind::ShowExisting { .. } => {
            event["action"] = json!(id);
            let display = action.display?;
            event["display"] = json!(display);
            if let Ok(picture) = graph.display(display)?.target {
                event["picture"] = json!(picture);
            }
            display
        }
        _ => return None,
    };
    s.display_time(display)?.checked_micros()
}

fn verification(
    check: PictureHashCheck,
    s: &AnalysisSession,
    f: &MediaFrame,
    action: Option<DecodeActionId>,
    out: &mut DecodeCoverage,
) -> Outcome {
    let mut event = crate::video::decode::picture_hash(&check);
    event["record"] = json!(f.id);
    event["track"] = json!(f.track_id);
    let _ = identify(s, f, action, &mut event);
    out.picture_hashes.push(event);
    if check.is_verified() {
        return Outcome::Ready;
    }
    match check {
        PictureHashCheck::Frame { .. } | PictureHashCheck::Compared { .. } => Outcome::Failed {
            kind: Failure::HashMismatch,
            stage: "picture_hash",
            at: f.id,
            reason: "picture_hash.mismatch",
        },
        PictureHashCheck::Invalid(error) => Outcome::Failed {
            kind: Failure::HashInvalid,
            stage: error.stage(),
            at: error.frame_id(),
            reason: error.diagnostic_or("picture_hash.invalid").code(),
        },
        PictureHashCheck::Incomplete(error) => {
            Outcome::Unavailable(Availability::UnverifiedPictureHash, Some(*error))
        }
        PictureHashCheck::Limit(error) => {
            Outcome::Unavailable(Availability::BudgetExceeded, Some(*error))
        }
        PictureHashCheck::Unsupported { .. } => {
            Outcome::Unavailable(Availability::UnverifiedPictureHash, None)
        }
    }
}

enum Outcome {
    Ready,
    Unavailable(Availability, Option<FrameError>),
    Failed {
        kind: Failure,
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
        kind: Failure::Decode,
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
    out: &mut DecodeCoverage,
) -> (Outcome, Option<DecodeActionId>) {
    let graph = s.presentation();
    if matches!(
        probes,
        Some(VideoProbes::PreviewOnly | VideoProbes::CodingUnits | VideoProbes::Av2Blocks)
    ) {
        // A trigger can release another record's reconstruction. Verify all
        // producers and explicit redisplays, counting each record only once.
        let mut result = (Outcome::Ready, None);
        for action in graph.actions_for_record(f.id) {
            let outcome = match action.kind {
                ActionKind::Configure(_) => continue,
                ActionKind::Reconstruct(id)
                    if graph
                        .picture(id)
                        .is_some_and(|p| p.output == PictureOutput::Hidden) =>
                {
                    Outcome::Unavailable(Availability::UnverifiedReconstruction, None)
                }
                ActionKind::Reconstruct(id) => video_outcome(
                    cursor.decode_selection(s, f.id, VideoSelection::Picture(id), || false),
                    s,
                    f,
                    Some(action.id),
                    out,
                ),
                ActionKind::ShowExisting { .. } => match action.display {
                    Some(id) => video_outcome(
                        cursor.decode_selection(s, f.id, VideoSelection::Display(id), || false),
                        s,
                        f,
                        Some(action.id),
                        out,
                    ),
                    None => Outcome::Unavailable(Availability::MissingPrerequisite, None),
                },
                ActionKind::Unresolved(_) => {
                    Outcome::Unavailable(Availability::MissingPrerequisite, None)
                }
            };
            if matches!(result.0, Outcome::Ready)
                || matches!(
                    (&result.0, &outcome),
                    (Outcome::Unavailable(..), Outcome::Failed { .. })
                )
            {
                result = (outcome, Some(action.id));
            }
        }
        if result.1.is_some() {
            return result;
        }
    }
    // Only region decoders expose slot usage for hidden reconstructions.
    // An intra-only picture has no references to verify.
    if probes == Some(VideoProbes::Regions)
        && graph
            .actions_for_record(f.id)
            .any(|a| matches!(a.kind, ActionKind::Reconstruct(_)))
    {
        match cursor.scan_pictures(s, f.id, || false) {
            Some(Ok(uses))
                if analyzer_runtime::reference_scan::verified_picture_uses(s, f.id, &uses) =>
            {
                if f.is_corrupted || f.is_error_propagated {
                    return (
                        Outcome::Failed {
                            kind: Failure::Damaged,
                            stage: "picture",
                            at: f.id,
                            reason: "corrupted",
                        },
                        None,
                    );
                }
                if !graph.actions_for_record(f.id).any(|a| {
                    matches!(
                        a.kind,
                        ActionKind::ShowExisting { .. } | ActionKind::Unresolved(_)
                    )
                }) {
                    return (Outcome::Ready, None);
                }
            }
            Some(Err(error)) => return (failure(error), None),
            Some(Ok(_)) => {
                return (
                    Outcome::Unavailable(Availability::UnverifiedReconstruction, None),
                    None,
                );
            }
            None => {
                return (
                    Outcome::Unavailable(Availability::NotImplemented, None),
                    None,
                );
            }
        }
    }
    (
        video_outcome(
            cursor.decode_cancellable(s, f.id, || false),
            s,
            f,
            None,
            out,
        ),
        None,
    )
}

fn video_outcome(
    state: DecodeState,
    s: &AnalysisSession,
    f: &MediaFrame,
    action: Option<DecodeActionId>,
    out: &mut DecodeCoverage,
) -> Outcome {
    match state {
        DecodeState::Ready(frame) => match frame.picture_hash {
            Some(check) => verification(check, s, f, action, out),
            None => Outcome::Ready,
        },
        DecodeState::CorruptedBestEffort { reason, .. } => Outcome::Failed {
            kind: Failure::Damaged,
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
            kind: Failure::AudioGap,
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
            && (request.selection.record.is_some()
                || crate::selection::matches_media_track(s, request.selection.track, f.track_id))
            && s.presentation().continuation_of(f).is_none()
    }) {
        out.selected += 1;
        if out.selected > limit {
            out.budget_exceeded += 1;
            out.next_record.get_or_insert(f.id);
            continue;
        }
        let support = action_decode_status(s, f);
        let (outcome, action) = if support != Availability::Available {
            (Outcome::Unavailable(support, None), None)
        } else if f.kind == FrameKind::Audio {
            (audio(&mut audio_cursor, s, f.id), None)
        } else {
            video(
                &mut video_cursor,
                s,
                f,
                playback.video_probes(s, f.id),
                &mut out,
            )
        };
        match outcome {
            Outcome::Ready => out.checked += 1,
            Outcome::Unavailable(reason, source) => {
                out.unavailable += 1;
                let mut event = json!({"record":f.id,"track":f.track_id,"status":"unavailable","reason":reason});
                let _ = identify(s, f, action, &mut event);
                if let Some(error) = source {
                    event["failed_record"] = json!(error.frame_id());
                    event["stage"] = json!(error.stage());
                    event["cause"] = json!(error.diagnostic_or("decode.unavailable").code());
                }
                out.exceptions.push(event);
            }
            Outcome::Failed {
                kind,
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
                let mut event = json!({"record":f.id,"track":f.track_id,"status":"failed","issue":id,
                    "failed_record":at,"stage":stage,"reason":reason});
                let pts = identify(s, f, action, &mut event);
                out.exceptions.push(event);
                diagnostics.push(DiagnosticIssue {
                    evidence: None,
                    id,
                    code: kind.code().into(),
                    severity: DiagnosticSeverity::Error,
                    title: format!("{} of record #{}", kind.title(), f.id.0),
                    detail: format!("Record #{} at {stage} ({reason})", at.0),
                    frame_id: Some(f.id),
                    packet_id: f.packet_ids.first().copied(),
                    timestamp_ms: pts.map(|us| us / 1000),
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
