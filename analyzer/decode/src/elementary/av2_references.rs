//! Scan every instruction of a record in coding order. A redisplay advances
//! the decoder but never becomes a user of the picture being shown.
use analyzer_core::presentation::{ActionKind, DecodeAction, PictureId};
use analyzer_playback::regions::{PictureUse, PictureUses};

use super::{
    AnalysisSession, Av2, Configuration, DecodePurpose, FrameError, FrameKind, MediaFrame, Record,
    Replay, ReplayGoal, ReplayPlan, Seek, SubUnitId, VideoIssue, assemblies, av2_blocks,
};

fn usage(
    session: &AnalysisSession,
    user: &DecodeAction,
    picture: PictureId,
    map: av2_blocks::Observation,
    stop: &mut dyn FnMut() -> bool,
) -> Result<PictureUse, VideoIssue> {
    let graph = session.presentation();
    let mut references = Vec::new();
    for source in map.selected_sources(stop)? {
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
        references.push(input);
    }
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
                    let blocks = decoded
                        .and_then(|d| d.blocks)
                        .ok_or("Missing AV2 reference observation")?;
                    // An unavailable observation discards the entire record's
                    // uses. Finish decoding so its successor retains a valid DPB.
                    match blocks.map_err(FrameError::from).and_then(|map| {
                        usage(session, action, picture, map, stop)
                            .map_err(|e| e.at(frame.id, "av2.references"))
                    }) {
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
