//! Expand the slice at a physical sample byte. The picture header and its
//! effective sequence are sufficient, even if reference pixels are missing.
use crate::{errors::VideoIssue, video::inspect_sample};
use analyzer_core::{AnalysisSession, InspectView, SubUnit};
use analyzer_inputs::H262Sample;
use analyzer_playback::FrameError;
use codec_mpeg_video::{
    VideoError,
    h262::{
        Headers,
        access::{AccessUnit, Configuration},
        slice::Slice,
    },
};
use tokio_util::bytes::Bytes;
use wire_codec::{
    Graft, GraftError, InspectFocus, InspectReport, SyntaxTree, WireInspect, WireInspectWith,
};

pub(crate) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    inspect_sample(
        session,
        unit,
        focus,
        cancelled,
        |bytes, offset, cancelled| {
            let input = H262Sample::for_inspection(session, unit.frame_id)
                .ok_or("Expected an indexed H.262 sample")?;
            let InspectReport { parsed, mut tree } = Headers::inspect_bytes(bytes.clone());
            if cancelled() {
                return Err(VideoIssue::Cancelled);
            }
            let error = match parsed {
                Ok(headers) => expand(&headers, input.configuration(), bytes, offset, &mut tree)?,
                Err(error) => Some(error),
            };
            Ok((
                tree,
                error.map(|err| VideoIssue::from(err).at(unit.frame_id, "mpeg2.slice")),
            ))
        },
    )
    .map_err(|err| err.at(unit.frame_id, "mpeg2.inspect"))
}

fn expand(
    headers: &Headers,
    config: Option<&Configuration>,
    bytes: &Bytes,
    offset: Option<usize>,
    tree: &mut SyntaxTree,
) -> Result<Option<VideoError>, VideoIssue> {
    let plan = match AccessUnit::plan(headers, config) {
        Ok(plan) => plan,
        Err(error) => return Ok(Some(error)),
    };
    let selected = std::iter::once(plan.first_picture())
        .chain(plan.second_field())
        .find_map(|pic| {
            let slices = pic.slices();
            let i = offset.map_or(0, |at| slices.partition_point(|s| s.range.end <= at));
            let unit = slices.get(i)?;
            offset
                .is_none_or(|at| unit.range.contains(&at))
                .then_some((unit, pic.context()))
        });
    let Some((slice, context)) = selected else {
        return Ok(None);
    };
    let range = slice.range.clone();
    let Some(parent) = tree
        .nodes
        .iter()
        .find(|n| n.desc == Headers::F.unit.descriptor() && n.span.byte_range() == range)
        .map(|n| n.id)
    else {
        if tree.output_budget_exhausted {
            return Ok(None);
        }
        return Err("Missing indexed MPEG-2 slice in the header tree".into());
    };
    let detail = Slice::inspect_bytes_with(bytes.slice(range.clone()), context);
    let root = detail.tree.root().ok_or("Missing H.262 slice root")?;
    // The slice grammar includes the prefix and vertical position. Replace
    // the entire start-code branch so those four bytes are owned only once.
    tree.clear_children(parent)?;
    match tree.try_graft(
        parent,
        Graft::Selected {
            tree: &detail.tree,
            roots: &[root.id],
            byte_shift: range.start as u32,
        },
    ) {
        Ok(_) => {}
        Err(GraftError::Budget) => {
            // Preserve the header view and distinguish a projection limit
            // from a failure of the coded data.
            *tree = Headers::inspect_bytes(bytes.clone()).tree;
            tree.mark_output_budget_exhausted();
        }
        Err(e) => return Err(e.into()),
    }
    Ok(detail.parsed.err())
}
