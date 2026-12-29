//! Expand one MPEG-4 Visual VOP in its original sample. Only B pictures
//! need another record, and only its I/P syntax is read.
use crate::{errors::VideoIssue, video::inspect_sample};
use analyzer_core::{AnalysisSession, FrameId, InspectView, SubUnit};
use analyzer_inputs::{VisualSample, indexed_visual_sample};
use analyzer_playback::FrameError;
use codec_mpeg_video::{
    VideoError,
    visual::{
        CodingType, Headers, Unit,
        access::Configuration,
        picture::{self, FutureReference, Picture, PictureContext},
    },
};
use wire_codec::{
    Graft, InspectFocus, InspectReport, NodeId, SyntaxTree, WireDecodeWith, WireInspectWith,
};

pub(crate) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    let id = unit.frame_id;
    inspect_sample(
        session,
        unit,
        focus,
        cancelled,
        |bytes, offset, cancelled| {
            let input = VisualSample::for_inspection(session, id)
                .ok_or("Expected an indexed MPEG-4 Visual sample")?;
            let context = input.timeline().context();
            let InspectReport { parsed, mut tree } =
                Headers::inspect_bytes_with(bytes.clone(), context);
            if cancelled() {
                return Err(VideoIssue::Cancelled);
            }
            let headers = match parsed {
                Ok(headers) => headers,
                Err(error) => return Ok((tree, Some(super::issue(error).at(id, "mpeg4.headers")))),
            };
            let plan = match input.timeline().clone().advance(&headers) {
                Ok(plan) => plan,
                Err(error) => return Ok((tree, Some(super::issue(error).at(id, "mpeg4.vop")))),
            };
            let range = plan.plane_range();
            if offset.is_some_and(|at| !range.contains(&at)) {
                return Ok((tree, None));
            }
            let Some(parent) = plane_node(&tree, &range) else {
                if tree.output_budget_exhausted {
                    return Ok((tree, None));
                }
                return Err("Missing indexed MPEG-4 Visual plane in the header tree".into());
            };

            let future;
            let picture_context = if plan.plane().vop_coding_type == CodingType::Bidirectional {
                let Some(reference) = input.future_reference() else {
                    let error = VideoError::Missing {
                        syntax: "future I/P reference for B-VOP syntax",
                    };
                    return Ok((tree, Some(super::issue(error).at(id, "mpeg4.future_vop"))));
                };
                future = match read_future(session, id, reference, plan.configuration(), cancelled)
                {
                    Ok(future) => future,
                    Err(VideoIssue::Cancelled) => return Err(VideoIssue::Cancelled),
                    Err(error) => return Ok((tree, Some(error.at(reference, "mpeg4.future_vop")))),
                };
                PictureContext::Future(&future)
            } else {
                PictureContext::Layer(plan.configuration().combined())
            };
            let detail = picture::inspect(
                bytes.slice(range.clone()),
                picture_context,
                offset.map(|at| at - range.start),
                cancelled,
            );
            let diagnostic = match detail.parsed {
                Err(VideoError::Cancelled) => return Err(VideoIssue::Cancelled),
                result => result
                    .err()
                    .map(|error| super::issue(error).at(id, "mpeg4.macroblocks")),
            };
            mount_plane(&mut tree, parent, &detail.tree, range.start as u32, || {
                Headers::inspect_bytes_with(bytes.clone(), context).tree
            })?;
            Ok((tree, diagnostic))
        },
    )
    .map_err(|err| err.at(id, "mpeg4.inspect"))
}

fn read_future(
    session: &AnalysisSession,
    target: FrameId,
    id: FrameId,
    configuration: &Configuration,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<FutureReference, VideoIssue> {
    let frame = session.frame(id).ok_or("Missing future I/P reference")?;
    let current = session.frame(target).ok_or("Missing B-VOP")?;
    if id >= target || frame.track_id != current.track_id || frame.codec != current.codec {
        return Err("Mismatched B-VOP reference".into());
    }
    let input = indexed_visual_sample(session, id).ok_or("Incomplete future I/P reference")?;
    let bytes = session.source.slice_bytes(frame.payload_range.clone())?;
    let headers = Headers::decode_with_exact(bytes.clone(), input.timeline().context())?;
    let plan = input.timeline().clone().advance(&headers)?;
    if plan.next_configuration() != Some(configuration) {
        return Err("Mismatched B-VOP reference configuration".into());
    }
    FutureReference::scan(
        bytes.slice(plan.plane_range()),
        configuration.combined(),
        cancelled,
    )
    .map_err(super::issue)
}

fn plane_node(tree: &SyntaxTree, range: &std::ops::Range<usize>) -> Option<NodeId> {
    tree.nodes
        .iter()
        .find(|n| {
            n.desc == Unit::F.video_object_plane.descriptor()
                && n.parent.and_then(|id| tree.get(id)).is_some_and(|u| {
                    u.desc == Headers::F.unit.descriptor() && u.span.byte_range() == *range
                })
        })
        .map(|n| n.id)
}

// Keep the original unit prefix, its indexed path, and all siblings. Only
// the body under video_object_plane changes from opaque texture to packets.
fn mount_plane(
    tree: &mut SyntaxTree,
    parent: NodeId,
    detail: &SyntaxTree,
    byte_shift: u32,
    reload: impl FnOnce() -> SyntaxTree,
) -> Result<(), VideoIssue> {
    let plane = detail
        .nodes
        .iter()
        .find(|n| n.desc == Picture::F.video_object_plane.descriptor())
        .ok_or("Missing MPEG-4 Visual picture body")?;
    let roots = detail
        .nodes
        .iter()
        .filter(|n| n.parent == Some(plane.id))
        .map(|n| n.id)
        .collect::<Vec<_>>();
    // A failed body parse can mark the scope as well as a leaf. The
    // budget fallback below restores the entire original header tree.
    tree.nodes[parent.index()].status = plane.status;
    super::replace_branch(
        tree,
        parent,
        Graft::Selected {
            tree: detail,
            roots: &roots,
            byte_shift,
        },
        reload,
    )
}
