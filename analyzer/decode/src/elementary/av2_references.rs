//! Scan every instruction of a record in coding order. A redisplay advances
//! the decoder but never becomes a user of the picture being shown.
use analyzer_core::presentation::{ActionKind, DecodeAction, PictureId};
use analyzer_playback::regions::{PictureUse, PictureUses};
use codec_av2::{assembly::Av2CodedFrame, frame::Av2FrameSources};

use super::{
    AnalysisSession, Av2, Configuration, DecodePurpose, FrameError, FrameKind, MediaFrame, Record,
    Replay, ReplayGoal, ReplayPlan, Seek, SubUnitId, VideoIssue, assemblies,
};

#[derive(Clone, Copy)]
pub(super) struct InactiveCopy {
    pub ref_idx: u8,
    pub slot: u8,
    pub source: SubUnitId,
}

/// AV2 §7.2 copies the entire stored picture when bru_inactive is set.
/// There is no tile map. Only call after the backend has accepted this
/// instruction and checked the BRU selection and reference slot mapping.
pub(super) fn inactive_copy(input: &Record<'_>, frame: &Av2CodedFrame) -> Option<InactiveCopy> {
    let prediction = frame.info().prediction.filter(|p| p.bru_inactive)?;
    let ref_idx = prediction.bru_ref?;
    let slots = frame.info().reference_slots()?;
    let unit = SubUnitId(u32::try_from(input.assembly.coded.start).ok()?);
    let Av2FrameSources::References(sources) = input.index.av2_sources(unit)? else {
        return None;
    };
    if slots.len() != sources.len() {
        return None;
    }
    let i = usize::from(ref_idx);
    Some(InactiveCopy {
        ref_idx,
        slot: *slots.get(i)?,
        source: (*sources.get(i)?)?,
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
    let sources = if let Some(copy) = decoded.copy {
        vec![copy.source]
    } else {
        decoded
            .blocks
            .ok_or_else(|| invalid("Missing AV2 reference observation".into()))??
            .selected_sources(stop)
            .map_err(invalid)?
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
    cursor: &mut Option<Box<Replay<Av2>>>,
    cancelled: &mut dyn FnMut() -> bool,
) -> PictureUses {
    let index = assemblies(session).ok_or_else(|| {
        VideoIssue::Invalid("Missing AV2 assembly index").at(target.id, "av2.references")
    })?;
    let graph = session.presentation();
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
            anchor: None,
            fork: None,
        },
        cursor,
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
                let first = SubUnitId(
                    u32::try_from(assembly.coded.start)
                        .map_err(|_| "Invalid AV2 coded unit index")?,
                );
                let action = actions
                    .next()
                    .filter(|a| a.units.first() == Some(&first) && a.track == frame.track_id)
                    .ok_or("Missing AV2 picture action")?;
                let picture = match action.kind {
                    ActionKind::Reconstruct(id) => Some(id),
                    ActionKind::ShowExisting { .. } => None,
                    ActionKind::Unresolved(reason) => return Err(reason.into()),
                    ActionKind::Configure(_) => unreachable!(),
                };
                let input = Record {
                    session,
                    index,
                    assembly,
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
