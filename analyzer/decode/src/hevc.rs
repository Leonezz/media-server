//! Replay HEVC pictures from the indexed access point. A leading RASL can
//! need an earlier GOP than the closest CRA. The same reconstruction and
//! record walk serve previews, sample probes and Wire Inspect pages.

mod blocks;
mod hash;
mod inputs;
mod reconstruct;

use analyzer_core::{
    AnalysisSession, ByteBacking, FrameId, InspectView, MediaFrame, PictureDetails,
    PictureReferences, SubUnit, SubUnitKind,
};
use analyzer_inputs::DecoderParameters;
use analyzer_playback::{DecodePurpose, MAX_ANALYSIS_RECORDS};
use codec_hevc::{decode::DecodeError, nalu::HevcNalUnit};
use tokio_util::bytes::Bytes;
use wire_codec::{InspectFocus, SyntaxTree, WireInspectWith};

use crate::{
    DecodedVideoFrame, FrameError,
    errors::VideoIssue,
    replay::{Configuration, Replay, ReplayGoal, ReplayPlan, Seek},
};
pub use blocks::{HevcBlock, HevcBlockMap};
use reconstruct::{Reconstructor, Request, preview};

#[derive(Default)]
pub(crate) struct HevcDecoder {
    replay: Option<Box<Replay<Reconstructor>>>,
}

fn decode_start(picture: &PictureReferences) -> Option<FrameId> {
    match picture.details {
        PictureDetails::ReferenceSet { decode_start, .. } => decode_start,
        _ => None,
    }
}

fn required_anchor(picture: &PictureReferences, id: FrameId) -> Result<FrameId, FrameError> {
    decode_start(picture).ok_or_else(|| {
        VideoIssue::Invalid("HEVC RASL skipped at random access: preceding GOP unavailable")
            .at(id, "hevc.seek")
    })
}

/// A continuous decoder would reconstruct the remaining RASLs, whereas a
/// restart at the target CRA skips them. Do not let a damaged leading picture
/// become an extra prerequisite just because the previous GOP is cached.
fn crosses_unread_rasl(
    session: &AnalysisSession,
    target: &MediaFrame,
    anchor: FrameId,
    cursor: &Replay<Reconstructor>,
) -> bool {
    let (start, last) = cursor.record_bounds();
    if start >= anchor || last.max(anchor) >= target.id {
        return false;
    }
    let track = session.track_frames(target.track_id);
    let first = track.partition_point(|&id| id <= last.max(anchor));
    let end = track.partition_point(|&id| id < target.id);
    // For a long preview jump, prefer the declared restart to scanning the GOP.
    end - first > MAX_ANALYSIS_RECORDS
        || track.range(first..end).any(|&id| {
            session
                .picture_references(id)
                .and_then(decode_start)
                .is_some_and(|key| key < anchor)
        })
}

fn plan(anchor: FrameId, probe: bool) -> ReplayPlan<Reconstructor> {
    ReplayPlan {
        configuration: Configuration::PerUnit,
        anchor: Some(anchor),
        fork: probe.then_some(Clone::clone),
    }
}

impl crate::video::PictureDecoder for HevcDecoder {
    fn supports_thumbnail(&self, session: &AnalysisSession, id: FrameId) -> bool {
        session.picture_references(id).is_some_and(|p| {
            decode_start(p).is_some() && !p.skipped_rasl() && p.missing_slot_count() == 0
        }) && session
            .hevc_decoder_parameters(id)
            .is_some_and(|params| params.supports_reconstruction)
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        mut capture: Option<&mut crate::prediction::Capture>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        let picture = session.picture_references(target.id).ok_or_else(|| {
            match session.reference_error(target.id) {
                Some(error) => VideoIssue::from(error.clone()),
                None => VideoIssue::Invalid("Missing HEVC slice or parameter sets"),
            }
            .at(target.id, "hevc.index")
        })?;
        let anchor = required_anchor(picture, target.id)?;
        if self
            .replay
            .as_deref()
            .is_some_and(|cursor| crosses_unread_rasl(session, target, anchor, cursor))
        {
            self.replay = None;
        }
        let mut result = None;
        let seek = Seek {
            session,
            target,
            observe_from: target.id,
            goal: ReplayGoal::Picture(purpose),
        };
        seek.run_from(
            plan(anchor, capture.is_some()),
            &mut self.replay,
            cancelled,
            blocked,
            |decoder, frame, stop| {
                let request = if frame.id == target.id {
                    Request::Display {
                        blocks: purpose != DecodePurpose::Thumbnail,
                        capture: capture.take(),
                    }
                } else {
                    Request::Reference
                };
                let decoded = decoder.push(session, frame, request, stop)?;
                if frame.id == target.id {
                    let picture = decoded.ok_or("No HEVC picture for the requested frame")?;
                    if !picture.output {
                        return Err("HEVC picture is marked for reference use only".into());
                    }
                    result = Some(preview(session, frame, picture, purpose, stop)?);
                }
                Ok(true)
            },
        )?;
        result.ok_or_else(|| {
            VideoIssue::Invalid("No HEVC picture for the requested frame")
                .at(target.id, "hevc.output")
        })
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    let id = unit.frame_id;
    let fail = |issue: VideoIssue| issue.at(id, "hevc.inspect");
    let invalid = || fail(VideoIssue::Invalid("Expected an indexed HEVC NAL unit"));
    let target = session.frame(id).ok_or_else(invalid)?;
    if !matches!(
        unit.kind,
        SubUnitKind::Tagged {
            schema: analyzer_inputs::units::HEVC_NALU,
            ..
        }
    ) || session.sub_unit(unit.id) != Some(unit)
        || matches!(focus,Some(InspectFocus::Byte(b)) if b>=unit.byte_range.len())
    {
        return Err(invalid());
    }
    let mut interrupted = false;
    let mut stop = || {
        interrupted |= cancelled();
        interrupted
    };
    if stop() {
        return Err(fail(VideoIssue::Cancelled));
    }
    let range = unit.byte_range.clone();
    let bytes = session
        .source
        .slice_bytes(range.clone())
        .map_err(|e| fail(VideoIssue::from(e)))?;
    let mut inspected = None;
    let mut error = None;
    if let Some(picture) = session.picture_references(id)
        && let Some(segment) = picture.slices.iter().position(|s| s.sub_unit_id == unit.id)
    {
        let seek = Seek {
            session,
            target,
            observe_from: id,
            goal: ReplayGoal::UnitSyntax { through: id },
        };
        let result = required_anchor(picture, id).and_then(|anchor| {
            seek.run_from(
                plan(anchor, false),
                &mut None,
                &mut stop,
                &mut None,
                |decoder, frame, check| {
                    let request = if frame.id == id {
                        Request::Syntax {
                            segment,
                            focus: focus.clone().unwrap_or(InspectFocus::Byte(0)),
                            tree: &mut inspected,
                        }
                    } else {
                        Request::Reference
                    };
                    decoder.push(session, frame, request, check)?;
                    Ok(true)
                },
            )
        });
        if stop() {
            return Err(fail(VideoIssue::Cancelled));
        }
        error = result.err();
    }
    let (tree, error) = match inspected {
        Some(tree) => (tree, error),
        None => {
            let empty = Default::default();
            let sets = session.hevc_parameter_sets(unit.id).unwrap_or(&empty);
            inspect_header(id, bytes.clone(), sets, error)
        }
    };
    if stop() {
        return Err(fail(VideoIssue::Cancelled));
    }
    Ok(InspectView::new(
        session,
        unit.inspect_target,
        &unit.label,
        ByteBacking::StreamSlice {
            outer_range: range.clone(),
            layer_range: range,
        },
        bytes,
        tree,
        error.map(crate::errors::video_inspection_error),
    ))
}

// The NAL header is independent of the seek anchor, previous segments and
// parameter sets. Its own failure always identifies the requested bytes.
// A successful header read leaves the reconstruction failure intact.
fn inspect_header(
    id: FrameId,
    bytes: Bytes,
    sets: &codec_hevc::slice::HevcParameterSets,
    replay: Option<FrameError>,
) -> (SyntaxTree, Option<FrameError>) {
    let report = HevcNalUnit::inspect_bytes_with(bytes, sets);
    let header = report
        .parsed
        .err()
        .map(|error| VideoIssue::from(DecodeError::Header(error)).at(id, "hevc.inspect"));
    (report.tree, header.or(replay))
}

#[test]
fn local_header_failure_precedes_replay_only_when_target_bytes_are_invalid() {
    use analyzer_core::InspectMessage;
    use wire_codec::{BitPos, NodeStatus};

    let target = FrameId(2);
    let sets = Default::default();
    for error in [
        VideoIssue::from(DecodeError::Unsupported("private-feature"))
            .at(FrameId(1), "picture.decode"),
        VideoIssue::from(DecodeError::Segment {
            segment: 0,
            ctu: 0,
            position: BitPos::from_byte(2),
            source: Box::new(DecodeError::Unsupported("private-feature")),
        })
        .at(target, "picture.decode"),
        VideoIssue::Invalid("unavailable anchor").at(target, "hevc.seek"),
    ] {
        let (tree, failure) =
            inspect_header(target, Bytes::from_static(&[0x82, 1]), &sets, Some(error));
        assert_eq!(tree.root().unwrap().status, NodeStatus::Invalid);
        let failure = failure.unwrap();
        assert_eq!(failure.frame_id(), target);
        assert_eq!(failure.stage(), "hevc.inspect");
        assert!(matches!(
            crate::errors::video_inspection_error(failure),
            InspectMessage::Invalid(_)
        ));
    }
    let replay =
        VideoIssue::from(DecodeError::Unsupported("private-feature")).at(target, "picture.decode");
    let (_, failure) = inspect_header(target, Bytes::from_static(&[0x7e, 1]), &sets, Some(replay));
    assert!(matches!(
        crate::errors::video_inspection_error(failure.unwrap()),
        InspectMessage::Unsupported { .. }
    ));
}
