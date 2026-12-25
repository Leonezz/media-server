//! Verify one field-local reconstruction against the retained native plane.
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_playback::{
    BlockProbe, DecodedVideoFrame, PredictionError,
    dependencies::Point,
    model::BlockRect,
    prediction::TracePoint,
    reconstruction::{
        Component, ReconstructionBlock, ResidualSource, Scan, Transform, TransformKind,
    },
    regions::{RegionProbe, SampleEvidence, SampleRows},
};
use codec_prores::{
    Field,
    decode::{BlockTrace, ColorPlane},
};

use super::blocks::{Observation, rows};
use crate::errors::VideoIssue;

pub(super) fn replay(
    session: &AnalysisSession,
    id: FrameId,
    expected: &DecodedVideoFrame,
    point: Point,
    component: Component,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<SampleEvidence, PredictionError> {
    let fail = |e: VideoIssue| e.at(id, "prores.replay");
    if cancelled() {
        return Err(fail(VideoIssue::Cancelled).into());
    }
    let observation = expected
        .blocks
        .as_ref()
        .and_then(|b| b.native::<Observation>())
        .ok_or("Missing ProRes slice map")?;
    let unit = observation
        .origin(TracePoint {
            visible: point,
            component,
        })
        .and_then(|origin| origin.resolve(session))
        .ok_or("Missing ProRes slice source")?;
    let target = session.frame(id).ok_or("Missing ProRes picture")?;
    let crop = observation.picture_geometry().crop;
    if unit.frame_id != id
        || target.is_corrupted
        || target.is_error_propagated
        || expected.block_error.is_some()
        || target.pts_ms != expected.pts_ms
        || expected.layout() != observation.plane_layout()
        || expected.source_bit_depth() != observation.frame.header.chroma.decoded_depth()
        || (expected.width(), expected.height()) != (crop.width, crop.height)
        || session
            .presentation()
            .displays_for_record(id)
            .all(|ev| ev.target.as_ref().ok() != Some(&observation.picture))
    {
        return Err("Stale or damaged ProRes preview".into());
    }
    let at = observation
        .frame
        .slice_at(point.0, point.1)
        .ok_or("Point outside the ProRes picture")?;
    let plane = match component {
        Component::Y => ColorPlane::Y,
        Component::Cb => ColorPlane::Cb,
        Component::Cr => ColorPlane::Cr,
    };
    let part = plane.partition(at.slice).range();
    if part.end > unit.byte_range.len() {
        return Err("ProRes partition outside the record".into());
    }
    let base = unit.byte_range.start;
    let bytes = session
        .source
        .slice_bytes(base + part.start..base + part.end)
        .map_err(|e| fail(e.into()))?;
    let trace = at.block(plane, bytes).map_err(|e| fail(e.into()))?;
    if cancelled() {
        return Err(fail(VideoIssue::Cancelled).into());
    }
    let rows = rows(at.field);
    let mut verified = false;
    for (i, &sample) in trace.samples.iter().enumerate() {
        let x = trace.origin.0 + i as u32 % 8;
        let y = rows
            .display_row(trace.origin.1 + i as u32 / 8)
            .ok_or("Invalid ProRes picture row")?;
        let Some((vx, vy)) = expected.layout().visible_luma(component, crop, (x, y)) else {
            continue;
        };
        if expected.component_at(component, vx, vy) != Some(sample) {
            return Err("ProRes block differs from the retained picture".into());
        }
        verified |= i == trace.selected;
    }
    if !verified {
        return Err("ProRes selection outside the visible plane".into());
    }
    evidence(trace, rows, expected.source_bit_depth())
}

fn evidence(
    trace: BlockTrace,
    rows: SampleRows,
    depth: u8,
) -> Result<SampleEvidence, PredictionError> {
    let center = 1u16 << (depth - 1);
    let residual = trace
        .unclipped
        .into_iter()
        .map(|value| {
            i32::try_from(value)
                .ok()
                .and_then(|v| v.checked_sub(i32::from(center)))
                .ok_or("ProRes unclipped value outside trace precision")
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut fields = vec![("level shift", center.to_string())];
    let source = if let Some(levels) = trace.levels {
        fields.push(("block", trace.index.to_string()));
        fields.push(("quantizer scale", trace.quantizer.to_string()));
        let scan = match trace.layout.field {
            Field::Progressive => "ProRes progressive",
            _ => "ProRes field",
        };
        ResidualSource::Coded(Box::new(Transform {
            kind: TransformKind::Named("ProRes IDCT"),
            qp: None,
            scan: Scan::Named(scan),
            scan_to_raster: trace.layout.scan().iter().map(|&i| i as u16).collect(),
            levels: levels.to_vec(),
            // ProRes keeps fractional weights through the IDCT. The
            // integer dequantized grid would misrepresent these inputs.
            dequantized: None,
            before_modification: None,
        }))
    } else {
        ResidualSource::Uncoded
    };
    Ok(SampleEvidence {
        rows,
        resampling: None,
        fields,
        input_error: None,
        selected: trace.selected,
        block: ReconstructionBlock {
            rect: BlockRect {
                x: trace.origin.0,
                y: trace.origin.1,
                width: 8,
                height: 8,
            },
            source,
            dc: None,
            predictor: vec![center; 64],
            residual,
            pre_filter: trace.samples.to_vec(),
        },
        inputs: Vec::new(),
        stages: Vec::new(),
    })
}
