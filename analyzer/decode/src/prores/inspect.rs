//! Expand one bounded entropy partition inside the ordinary ProRes
//! frame tree. The picture and slice table remain authoritative for offsets.
use analyzer_core::{AnalysisSession, ByteBacking, InspectView, SubUnit};
use analyzer_playback::FrameError;
use codec_prores::{
    Component, Picture, ProResError, ProResFrame, Slice,
    decode::{AlphaLayout, AlphaSamples, Coefficients, ColorPlane},
};
use tokio_util::bytes::Bytes;
use wire_codec::{FieldSpec, Graft, InspectFocus, InspectReport, SyntaxTree, WireInspectWith};

use crate::errors::VideoIssue;

pub(crate) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    let mut read = || -> Result<_, VideoIssue> {
        if cancelled() {
            return Err(VideoIssue::Cancelled);
        }
        let framing = analyzer_inputs::prores_framing(unit).ok_or("Expected a ProRes frame")?;
        let owner = session.frame(unit.frame_id).ok_or("Missing ProRes owner")?;
        if session.sub_unit(unit.id) != Some(unit)
            || !owner.sub_units.contains(&unit.id)
            || unit.byte_range != owner.payload_range
        {
            return Err("Mismatched ProRes unit".into());
        }
        let bytes = session.source.slice_bytes(unit.byte_range.clone())?;
        let offset = match focus {
            None => None,
            Some(InspectFocus::Byte(n)) if n < bytes.len() => Some(n),
            _ => return Err("Invalid ProRes partition focus".into()),
        };
        let InspectReport { parsed, mut tree } =
            ProResFrame::inspect_bytes_with(bytes.clone(), framing);
        if cancelled() {
            return Err(VideoIssue::Cancelled);
        }
        let diagnostic = match parsed {
            Ok(frame) => expand(&frame, &bytes, offset, &mut tree)?,
            Err(e) => Some(e),
        };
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
            diagnostic.map(|e| {
                VideoIssue::from(e)
                    .at(unit.frame_id, "prores.partition")
                    .summary()
                    .to_owned()
            }),
        ))
    };
    read().map_err(|e| e.at(unit.frame_id, "prores.inspect"))
}

fn selection(frame: &ProResFrame, offset: Option<usize>) -> Option<(&Picture, &Slice)> {
    for picture in &frame.pictures {
        let Some(at) = offset else {
            return Some((picture, picture.slices.first()?));
        };
        let index = picture.slices.partition_point(|s| s.range().end <= at);
        if let Some(slice) = picture.slices.get(index)
            && slice.range().contains(&at)
        {
            return Some((picture, slice));
        }
    }
    None
}

fn expand(
    frame: &ProResFrame,
    bytes: &Bytes,
    offset: Option<usize>,
    tree: &mut SyntaxTree,
) -> Result<Option<ProResError>, VideoIssue> {
    let Some((picture, slice)) = selection(frame, offset) else {
        return Ok(None);
    };
    let selected = |component: Component| offset.is_some_and(|at| component.range().contains(&at));
    let f = Slice::F;
    if let Some(alpha) = slice.alpha.filter(|&part| selected(part)) {
        let rows = (picture.height - slice.mb_y * 16).min(16);
        let layout = AlphaLayout::slice(frame.header.alpha, slice.width_in_mb, rows as u8)?;
        let detail = AlphaSamples::inspect_bytes_with(bytes.slice(alpha.range()), layout);
        return join(tree, alpha, f.alpha, detail);
    }
    let (plane, field) = if selected(slice.cb) {
        (ColorPlane::Cb, f.cb)
    } else if selected(slice.cr) {
        (ColorPlane::Cr, f.cr)
    } else {
        (ColorPlane::Y, f.luma)
    };
    let part = plane.partition(slice);
    let layout = plane.layout(frame.header.chroma, picture.field, slice)?;
    let detail = Coefficients::inspect_bytes_with(bytes.slice(part.range()), layout);
    join(tree, part, field, detail)
}

fn join<T>(
    tree: &mut SyntaxTree,
    part: Component,
    field: FieldSpec,
    detail: InspectReport<T, ProResError>,
) -> Result<Option<ProResError>, VideoIssue> {
    let range = part.range();
    let parent = tree
        .nodes
        .iter()
        .find(|n| n.desc == field.descriptor() && n.span.byte_range() == range)
        .ok_or("ProRes partition outside the captured syntax tree")?
        .id;
    let root = detail.tree.root().ok_or("Missing ProRes partition root")?;
    tree.try_graft(
        parent,
        Graft::Selected {
            tree: &detail.tree,
            roots: &[root.id],
            byte_shift: range.start as u32,
        },
    )?;
    Ok(detail.parsed.err())
}
