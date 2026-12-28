//! Intraframe providers associate a whole display with a single file
//! record. They share display ownership and replay checks, never syntax.
use analyzer_core::{AnalysisSession, FrameId, MediaFrame, SubUnit, presentation::PictureId};
use analyzer_playback::{
    DecodePurpose, DecodedVideoFrame, PredictionError, prediction::UnitOrigin,
};

use crate::{errors::VideoIssue, replay::PictureTarget};

pub(super) fn supports_thumbnail(s: &AnalysisSession, id: FrameId) -> bool {
    s.presentation().has_display(id) == Some(true)
        && s.frame(id)
            .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
}

/// Allow best-effort reconstruction of a damaged record without attaching
/// a map. An explicit display selection must always resolve.
pub(super) fn picture(
    session: &AnalysisSession,
    target: &MediaFrame,
    purpose: DecodePurpose,
) -> Result<Option<PictureId>, VideoIssue> {
    if target.is_corrupted && !matches!(purpose, DecodePurpose::Preview(Some(_))) {
        return Ok(None);
    }
    let display = PictureTarget::display(session, target.id, purpose)?;
    if display.record != target.id {
        return Err(VideoIssue::Invalid(
            "Intra display belongs to another record",
        ));
    }
    Ok(
        (purpose != DecodePurpose::Thumbnail
            && !target.is_corrupted
            && !target.is_error_propagated)
            .then_some(display.picture),
    )
}

pub(super) fn replay_unit<'a>(
    session: &'a AnalysisSession,
    id: FrameId,
    expected: &DecodedVideoFrame,
    picture: PictureId,
    origin: &UnitOrigin,
) -> Result<&'a SubUnit, PredictionError> {
    let unit = origin
        .resolve(session)
        .ok_or("Intra source no longer available")?;
    let target = session.frame(id).ok_or("Missing intra picture")?;
    if unit.frame_id != id
        || target.is_corrupted
        || target.is_error_propagated
        || expected.block_error.is_some()
        || target.pts_ms != expected.pts_ms
        || session
            .presentation()
            .displays_for_record(id)
            .all(|ev| ev.target.as_ref().ok() != Some(&picture))
    {
        return Err("Stale or damaged intra preview".into());
    }
    Ok(unit)
}
