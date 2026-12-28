//! Replay HEVC pictures from the indexed access point. A leading RASL can
//! need an earlier GOP than the closest CRA. The same reconstruction and
//! record walk serve previews, sample probes and Wire Inspect pages.

mod blocks;
mod hash;
mod inputs;
mod reconstruct;

use analyzer_core::{
    AnalysisSession, FrameId, InspectView, MediaFrame, PictureDetails, PictureReferences, SubUnit,
    SubUnitKind,
};
use analyzer_inputs::DecoderParameters;
use analyzer_playback::{DecodePurpose, MAX_ANALYSIS_RECORDS};
use codec_hevc::{decode::DecodeError, nalu::HevcNalUnit};
use wire_codec::{InspectFocus, WireInspectWith};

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

// A non-output picture can still be needed for replay or syntax inspection.
// Reject only direct display requests, before touching the warm cursor.
fn required_output_anchor(picture: &PictureReferences, id: FrameId) -> Result<FrameId, FrameError> {
    let anchor = required_anchor(picture, id)?;
    if picture.output_suppressed() {
        return Err(
            VideoIssue::Invalid("HEVC picture is marked for reference use only")
                .at(id, "hevc.output"),
        );
    }
    Ok(anchor)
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
        let supported = |source| {
            session.picture_references(source).is_some_and(|p| {
                decode_start(p).is_some() && !p.output_suppressed() && p.missing_slot_count() == 0
            }) && session
                .hevc_decoder_parameters(source)
                .is_some_and(|params| params.supports_reconstruction)
        };
        supported(id)
            && session
                .presentation()
                .field_pair(id)
                .is_none_or(|pair| pair.first() == id && supported(pair.second()))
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
        // Native analysis, probes and hashes always select one coded
        // picture. Only display requests can span two independent fields.
        let pair = (purpose == DecodePurpose::Thumbnail)
            .then(|| session.presentation().field_pair(target.id))
            .flatten()
            .filter(|p| p.first() == target.id);
        let other = pair.map_or(target.id, |p| p.second());
        let observe_from = target.id.min(other);
        let last = session.frame(target.id.max(other)).ok_or_else(|| {
            VideoIssue::Invalid("Missing HEVC field record").at(other, "hevc.index")
        })?;
        let start = |id| {
            let picture = session.picture_references(id).ok_or_else(|| {
                match session.reference_error(id) {
                    Some(error) => VideoIssue::from(error.clone()),
                    None => VideoIssue::Invalid("Missing HEVC slice or parameter sets"),
                }
                .at(id, "hevc.index")
            })?;
            required_output_anchor(picture, id)
        };
        let mut anchor = start(target.id)?;
        if other != target.id {
            anchor = anchor.min(start(other)?);
        }
        if self
            .replay
            .as_deref()
            .is_some_and(|cursor| crosses_unread_rasl(session, last, anchor, cursor))
        {
            self.replay = None;
        }
        let mut result = None;
        let mut earlier = None;
        let seek = Seek {
            session,
            target: last,
            observe_from,
            goal: ReplayGoal::Picture(purpose),
        };
        seek.run_from(
            plan(anchor, capture.is_some()),
            &mut self.replay,
            cancelled,
            blocked,
            |decoder, frame, stop| {
                let selected = frame.id == target.id || frame.id == other;
                let request = if selected {
                    Request::Display {
                        blocks: purpose != DecodePurpose::Thumbnail,
                        capture: capture.take(),
                    }
                } else {
                    Request::Reference
                };
                let decoded = decoder.push(session, frame, request, stop)?;
                if selected {
                    let picture = decoded.ok_or("No HEVC picture for the requested frame")?;
                    if !picture.decoded.output {
                        return Err("HEVC picture is marked for reference use only".into());
                    }
                    if let Some(pair) = pair {
                        if frame.id == observe_from {
                            earlier = Some(picture.decoded.image);
                        } else {
                            let saved = earlier.take().ok_or("Missing first decoded HEVC field")?;
                            let fields = if observe_from == pair.first() {
                                [&*saved, &*picture.decoded.image]
                            } else {
                                [&*picture.decoded.image, &*saved]
                            };
                            result = Some(reconstruct::weave(target, pair, fields, stop)?);
                        }
                    } else {
                        result = Some(preview(session, frame, picture, purpose, stop)?);
                    }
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
    let backing = analyzer_inputs::hevc_unit_backing(session, id, unit.id)
        .map_err(|e| fail(VideoIssue::from(e)))?;
    if matches!(focus,Some(InspectFocus::Byte(b)) if b>=backing.byte_len()) {
        return Err(invalid());
    }
    let bytes = backing
        .bytes(session)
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
                            focus: focus.unwrap_or(InspectFocus::Byte(0)),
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
        error = result.err().map(|e| e.summary().to_owned());
    }
    // Non-VCL units, unavailable prerequisites and unsupported picture tools
    // still expose the ordinary syntax. Preserve any reconstruction error.
    let tree = match inspected {
        Some(tree) => tree,
        None => {
            let empty = Default::default();
            let sets = session.hevc_parameter_sets(unit.id).unwrap_or(&empty);
            let report = HevcNalUnit::inspect_bytes_with(bytes.clone(), sets);
            if let Err(header) = report.parsed {
                error.get_or_insert_with(|| {
                    fail(VideoIssue::from(DecodeError::Header(header)))
                        .summary()
                        .to_owned()
                });
            }
            report.tree
        }
    };
    if stop() {
        return Err(fail(VideoIssue::Cancelled));
    }
    Ok(InspectView::new(
        session,
        unit.inspect_target,
        &unit.label,
        backing,
        bytes,
        tree,
        error,
    ))
}
