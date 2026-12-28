//! Intraframe providers associate a whole display with a single file
//! record. They share display ownership and replay checks, never syntax.
use analyzer_core::{
    AnalysisSession, ByteBacking, FrameId, InspectView, MediaFrame, SubUnit,
    presentation::PictureId,
};
use analyzer_playback::{
    DecodePurpose, DecodedVideoFrame, FrameError, PredictionError, prediction::UnitOrigin,
};

use tokio_util::bytes::Bytes;
use wire_codec::{InspectFocus, SyntaxTree};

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

/// A complete intra picture owns exactly its indexed payload. A codec may
/// refine the tree and annotate a damaged picture, but cannot substitute
/// another byte domain or extend the record to complete a truncated field.
pub(super) fn inspect(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
    expand: impl FnOnce(
        &Bytes,
        Option<usize>,
        &mut dyn FnMut() -> bool,
    ) -> Result<(SyntaxTree, Option<FrameError>), VideoIssue>,
) -> Result<InspectView, VideoIssue> {
    if cancelled() {
        return Err(VideoIssue::Cancelled);
    }
    let owner = session
        .frame(unit.frame_id)
        .ok_or("Missing intra picture")?;
    if session.sub_unit(unit.id) != Some(unit)
        || !owner.sub_units.contains(&unit.id)
        || unit.byte_range != owner.payload_range
    {
        return Err("Mismatched intra picture unit".into());
    }
    let offset = match focus {
        None => None,
        Some(InspectFocus::Byte(n)) if n < unit.byte_range.len() => Some(n),
        _ => return Err("Invalid intra picture byte focus".into()),
    };
    let bytes = session.source.slice_bytes(unit.byte_range.clone())?;
    let (tree, diagnostic) = expand(&bytes, offset, cancelled)?;
    if cancelled() {
        return Err(VideoIssue::Cancelled);
    }
    Ok(InspectView::new(
        session,
        unit.inspect_target,
        &unit.label,
        ByteBacking::StreamSlice {
            layer_range: unit.byte_range.clone(),
            outer_range: owner.byte_range.clone(),
        },
        bytes,
        tree,
        diagnostic.map(|error| error.summary().to_owned()),
    ))
}
