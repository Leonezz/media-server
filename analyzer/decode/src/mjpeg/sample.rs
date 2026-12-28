//! Re-run the entropy grammar on demand for one component block, and
//! verify every visible reconstructed sample against the locked picture.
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
use codec_jpeg::decode::{BlockTrace, trace_block};

use super::{SIDE, blocks::Observation, issue};
use crate::{errors::VideoIssue, intra};

pub(super) fn replay(
    session: &AnalysisSession,
    id: FrameId,
    expected: &DecodedVideoFrame,
    point: Point,
    component: Component,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<SampleEvidence, PredictionError> {
    let fail = |e: VideoIssue| e.at(id, "jpeg.replay");
    if cancelled() {
        return Err(fail(VideoIssue::Cancelled).into());
    }
    let observation = expected
        .blocks
        .as_ref()
        .and_then(|b| b.native::<Observation>())
        .ok_or("Missing JPEG block map")?;
    let origin = observation
        .origin(TracePoint {
            visible: point,
            component,
        })
        .ok_or("Point outside JPEG component")?;
    let unit = intra::replay_unit(session, id, expected, observation.picture, &origin)?;
    if expected.layout() != observation.plane_layout()
        || expected.source_bit_depth() != observation.depth
        || (expected.width(), expected.height()) != observation.size
        || analyzer_inputs::indexed_jpeg_unit(session, id).map(|u| u.id) != Some(unit.id)
    {
        return Err("Stale JPEG preview".into());
    }
    let (x, y) = expected
        .component_point(component, point)
        .ok_or("Point outside JPEG component")?;
    let channel = observation
        .components
        .id(component)
        .ok_or("Missing JPEG component")?;
    let bytes = session
        .source
        .slice_bytes(unit.byte_range.clone())
        .map_err(|e| fail(e.into()))?;
    let trace = trace_block(bytes, channel, x as usize, y as usize, cancelled)
        .map_err(|e| fail(issue(e)))?;
    if cancelled() {
        return Err(fail(VideoIssue::Cancelled).into());
    }
    let crop = observation.picture_geometry().crop;
    let rect = BlockRect {
        x: trace.block_x as u32 * SIDE,
        y: trace.block_y as u32 * SIDE,
        width: SIDE,
        height: SIDE,
    };
    let mut selected = None;
    let samples = trace.samples();
    for (i, &value) in samples.as_flattened().iter().enumerate() {
        let at = (rect.x + i as u32 % SIDE, rect.y + i as u32 / SIDE);
        let Some((vx, vy)) = expected.visible_luma(component, crop, at) else {
            continue;
        };
        if expected.component_at(component, vx, vy) != Some(value) {
            return Err("JPEG block differs from the retained picture".into());
        }
        if at == (x, y) {
            selected = Some(i);
        }
    }
    let selected = selected.ok_or("JPEG selection outside the visible plane")?;
    let center = 1u16 << (trace.precision as u8 - 1);
    let residual = trace
        .residual()
        .into_iter()
        .flatten()
        .map(|value| i32::try_from(value).map_err(|_| "JPEG residual outside trace precision"))
        .collect::<Result<Vec<_>, _>>()?;
    let (levels, scaled) = trace.transform_input();
    let source = ResidualSource::Coded(Box::new(Transform {
        kind: TransformKind::Named("JPEG IDCT"),
        qp: None,
        scan: Scan::Zigzag,
        scan_to_raster: BlockTrace::SCAN_TO_RASTER
            .iter()
            .map(|&v| v as u16)
            .collect(),
        levels: levels.to_vec(),
        dequantized: Some(scaled.to_vec()),
        before_modification: None,
    }));
    Ok(SampleEvidence {
        rows: SampleRows::Frame,
        resampling: None,
        fields: fields(&trace, center),
        input_error: None,
        selected,
        block: ReconstructionBlock {
            rect,
            source,
            dc: None,
            predictor: vec![center; samples.as_flattened().len()],
            residual,
            pre_filter: samples.as_flattened().to_vec(),
        },
        inputs: Vec::new(),
        stages: Vec::new(),
    })
}

/// Physical positions below are relative to the exact JPEG record. In a
/// progressive image a previous block may own the end-of-band decision.
fn fields(trace: &BlockTrace, center: u16) -> Vec<(&'static str, String)> {
    let mut fields = vec![
        ("component ID", trace.component.to_string()),
        ("level shift", center.to_string()),
        (
            "DQT destination",
            u8::from(trace.quantization.destination).to_string(),
        ),
        ("DQT image bytes", format!("{:?}", trace.table_segment)),
    ];
    for scan in &trace.scans {
        fields.push((
            "scan",
            format!(
                "{} · interval {} · MCU {}",
                scan.scan, scan.interval, scan.mcu
            ),
        ));
        if let Some(dc) = scan.dc_predictor {
            fields.push(("DC predictor", dc.to_string()));
        }
        if !scan.source.is_empty() {
            fields.push(("image bits", format!("{:?}", scan.source)));
        }
        if let Some(ref eob) = scan.inherited_eob {
            fields.push(("inherited EOB bits", format!("{eob:?}")));
        }
    }
    fields
}
