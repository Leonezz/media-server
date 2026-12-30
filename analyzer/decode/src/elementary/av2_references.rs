//! Scan every instruction of a record in coding order. A redisplay advances
//! the decoder but never becomes a user of the picture being shown.
use analyzer_core::presentation::{ActionKind, DecodeAction, PictureId};
use analyzer_playback::regions::{PictureUse, PictureUses};
use codec_av2::{assembly::Av2CodedFrame, frame::Av2FrameSources};

use super::{
    AnalysisSession, Av2Cursor, Av2Path, Configuration, DecodePurpose, FrameError, FrameKind,
    MediaFrame, Record, ReplayGoal, ReplayPlan, Seek, SubUnitId, VideoIssue, assemblies,
};

#[derive(Clone, Copy)]
pub(super) struct InactiveCopy {
    pub ref_idx: u8,
    pub slot: u8,
    pub source: SubUnitId,
}

/// Bind whole-picture selections only after the decoder has checked the
/// pre-refresh slot mapping and the ordered §7.9.1 pair against the bitstream.
#[derive(Clone, Copy)]
pub(super) enum Prediction {
    Inactive(InactiveCopy),
    TipOutput([SubUnitId; 2]),
    TipReference([SubUnitId; 2]),
}

impl Prediction {
    pub(super) fn inactive(self) -> Option<InactiveCopy> {
        match self {
            Self::Inactive(copy) => Some(copy),
            _ => None,
        }
    }
}

pub(super) fn prediction(input: &Record<'_>, frame: &Av2CodedFrame) -> Option<Prediction> {
    let p = frame.info().prediction?;
    if !p.bru_inactive && p.tip_reference_pair.is_none() {
        return None;
    }
    let slots = frame.info().reference_slots()?;
    let unit = SubUnitId(u32::try_from(input.assembly.coded.start).ok()?);
    let Av2FrameSources::References(sources) = input.index.av2_sources(unit)? else {
        return None;
    };
    if slots.len() != sources.len() {
        return None;
    }
    let source = |i: u8| sources.get(usize::from(i)).copied().flatten();
    if p.bru_inactive {
        // AV2 §7.2 copies the entire stored picture without a tile payload.
        let ref_idx = p.bru_ref?;
        return Some(Prediction::Inactive(InactiveCopy {
            ref_idx,
            slot: *slots.get(usize::from(ref_idx))?,
            source: source(ref_idx)?,
        }));
    }
    let [left, right] = p.tip_reference_pair?;
    let pair = [source(left)?, source(right)?];
    Some(if frame.header().obu_type.is_tip_frame() {
        Prediction::TipOutput(pair)
    } else {
        Prediction::TipReference(pair)
    })
}

pub(super) fn resolve(
    session: &AnalysisSession,
    user: &DecodeAction,
    picture: PictureId,
    source: SubUnitId,
) -> Result<PictureId, VideoIssue> {
    let graph = session.presentation();
    let producer = graph
        .action_for_unit(source)
        .filter(|a| a.track == user.track && a.units.first() == Some(&source))
        .ok_or("Missing AV2 reference producer")?;
    let ActionKind::Reconstruct(input) = producer.kind else {
        return Err("AV2 reference is not a reconstruction".into());
    };
    if input >= picture
        || graph
            .picture(input)
            .is_none_or(|p| p.producer != producer.id)
    {
        return Err("AV2 reference disagrees with the picture index".into());
    }
    Ok(input)
}

fn usage(
    session: &AnalysisSession,
    user: &DecodeAction,
    picture: PictureId,
    decoded: super::Av2Reconstruction,
    stop: &mut dyn FnMut() -> bool,
) -> Result<PictureUse, FrameError> {
    let invalid = |e: VideoIssue| e.at(user.record, "av2.references");
    let sources = match decoded.prediction {
        Some(Prediction::Inactive(copy)) => vec![copy.source],
        Some(Prediction::TipOutput(pair)) => pair.to_vec(),
        other => {
            let tip = match other {
                Some(Prediction::TipReference(pair)) => Some(pair),
                _ => None,
            };
            decoded
                .blocks
                .ok_or_else(|| invalid("Missing AV2 reference observation".into()))??
                .selected_sources(tip, stop)
                .map_err(invalid)?
        }
    };
    let references = sources
        .into_iter()
        .map(|source| resolve(session, user, picture, source).map_err(invalid))
        .collect::<Result<_, _>>()?;
    Ok(PictureUse {
        picture,
        references,
    })
}

pub(super) fn scan(
    session: &AnalysisSession,
    target: &MediaFrame,
    cursor: &mut Av2Cursor,
    cancelled: &mut dyn FnMut() -> bool,
) -> PictureUses {
    let index = assemblies(session).ok_or_else(|| {
        VideoIssue::Invalid("Missing AV2 assembly index").at(target.id, "av2.references")
    })?;
    let graph = session.presentation();
    // A projected-out sample has no codec actions to measure, even before
    // the first selected restart. Keep the cursor at the previous picture.
    // Its next seek will check continuity and replay the intervening syntax.
    if index.excluded_av2_sample(session.format, target) {
        if cancelled() {
            return Err(VideoIssue::Cancelled.at(target.id, "av2.references"));
        }
        if target.is_corrupted || target.is_error_propagated {
            return Err(VideoIssue::Invalid("Damaged AV2 sample").at(target.id, "av2.references"));
        }
        return Ok(Vec::new());
    }
    let path = Av2Path::resolve(session, index, target.id, None);
    let mut result: PictureUses = Ok(Vec::new());
    let seek = Seek {
        session,
        target,
        observe_from: target.id,
        goal: ReplayGoal::Picture(DecodePurpose::Analysis),
    };
    seek.run_from(
        ReplayPlan {
            configuration: Configuration::PerUnit,
            anchor: path.anchor,
            fork: None,
        },
        cursor.select(&path),
        cancelled,
        &mut None,
        |decoder, frame, stop| {
            let mut actions = graph
                .actions_for_record(frame.id)
                .filter(|a| !matches!(a.kind, ActionKind::Configure(_)));
            let mut instructions = index.for_record(frame.id).peekable();
            if instructions.peek().is_none()
                && matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
            {
                return Err("Unresolved AV2 picture on the replay path".into());
            }
            for assembly in instructions {
                if stop() {
                    return Err(VideoIssue::Cancelled);
                }
                let input = Record {
                    session,
                    index,
                    assembly,
                    ignore_points: path.ignore_points,
                };
                if matches!(
                    assembly.syntax,
                    super::FrameSyntax::Av2 {
                        step: codec_av2::assembly::Av2DecodeStep::DiscardLeading,
                        ..
                    }
                ) {
                    // These instructions advance the coded order without a picture action.
                    if path.includes(assembly) && decoder.advance(&input, false, stop)?.is_some() {
                        return Err("Discarded AV2 leading frame produced a picture".into());
                    }
                    continue;
                }
                let first = SubUnitId(
                    u32::try_from(assembly.coded.start)
                        .map_err(|_| "Invalid AV2 coded unit index")?,
                );
                let action = actions
                    .next()
                    .filter(|a| a.units.first() == Some(&first) && a.track == frame.track_id)
                    .ok_or("Missing AV2 picture action")?;
                if !path.includes(assembly) {
                    continue;
                }
                let picture = match action.kind {
                    ActionKind::Reconstruct(id) => Some(id),
                    ActionKind::ShowExisting { .. } => None,
                    ActionKind::Unresolved(reason) => return Err(reason.into()),
                    ActionKind::Configure(_) => unreachable!(),
                };
                let observe = frame.id == target.id && picture.is_some() && result.is_ok();
                let decoded = decoder.advance(&input, observe, stop)?;
                if decoded.is_some() != picture.is_some() {
                    return Err("AV2 output disagrees with the picture index".into());
                }
                if frame.id == target.id
                    && let (Some(picture), Ok(uses)) = (picture, &mut result)
                {
                    let decoded = decoded.ok_or("Missing AV2 reconstruction")?;
                    // An unavailable observation discards the entire record's
                    // uses. Finish decoding so its successor retains a valid DPB.
                    match usage(session, action, picture, decoded, stop) {
                        Ok(usage) => uses.push(usage),
                        Err(error) => result = Err(error),
                    }
                }
            }
            if actions.next().is_some() {
                return Err("Incomplete AV2 action replay".into());
            }
            Ok(true)
        },
    )?;
    result
}
