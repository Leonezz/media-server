use analyzer_core::{
    AnalysisSession,
    model::{BlockRect, MotionVector, SampleRows},
    presentation::PictureOutput,
};
use analyzer_playback::{
    BlockMap, ChannelView, DecodeState, DecodedVideoFrame, PictureHashCheck, VideoSelection,
    model::{CodingUnit, SpatialMotion, SpatialSubblock, SpatialTranslation},
    regions::Displacement,
};
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use serde_json::{Value, json};
use yams_diagnostics::Diagnostic;

use super::{Operation, Request, Target};
use crate::{InputArgs, ProbeError, output::Report};

pub(crate) fn decode(
    s: &AnalysisSession,
    target: Target,
) -> Result<(DecodedVideoFrame, Option<analyzer_playback::FrameError>), ProbeError> {
    let selection = match (target.action, target.display, target.picture) {
        (None, _, _) => VideoSelection::for_record(s, target.record),
        (_, Some(display), _) => VideoSelection::Display(display),
        (_, _, Some(picture)) => {
            if s.presentation()
                .picture(picture)
                .is_some_and(|p| p.output == PictureOutput::Hidden)
            {
                return Err(ProbeError::Unavailable(
                    "hidden picture has no preview, use video refs or select a --display",
                ));
            }
            VideoSelection::Picture(picture)
        }
        _ => {
            return Err(ProbeError::Unavailable(
                "no resolved picture for this selection",
            ));
        }
    };
    let mut cursor = analyzer_decode::playback().video();
    match cursor.decode_selection(s, target.record, selection, || false) {
        DecodeState::Ready(frame) => Ok((frame, None)),
        DecodeState::CorruptedBestEffort { frame, reason } => Ok((frame, Some(reason))),
        DecodeState::Undecodable { missing_prereq, .. } => Err(missing_prereq.into()),
    }
}

pub(crate) fn picture_hash(check: &PictureHashCheck) -> Value {
    match check {
        PictureHashCheck::Frame { method, matches } => {
            let status = if *matches { "verified" } else { "mismatch" };
            json!({"method":method,"status":status,"scope":"frame"})
        }
        PictureHashCheck::Compared { method, .. } => {
            let components = check
                .components()
                .map(|(c, ok)| (c.label().to_owned(), Value::Bool(ok)))
                .collect::<serde_json::Map<_, _>>();
            let status = if check.is_verified() {
                "verified"
            } else {
                "mismatch"
            };
            json!({"method":method,"status":status,"components":components})
        }
        PictureHashCheck::Unsupported { hash_type } => {
            json!({"status":"unsupported","hash_type":hash_type})
        }
        PictureHashCheck::Invalid(error) => {
            json!({"status":"invalid","stage":error.stage(),"cause":error.diagnostic_or("picture_hash.invalid").code()})
        }
        PictureHashCheck::Incomplete(error) | PictureHashCheck::Limit(error) => {
            let status = if matches!(check, PictureHashCheck::Limit(_)) {
                "budget_exceeded"
            } else {
                "incomplete"
            };
            json!({"status":status,"stage":error.stage(),"cause":error.diagnostic_or("picture_hash.incomplete").code()})
        }
    }
}

/// A delayed display retains the producing picture's declaration. An
/// explicit show-existing instruction can carry its own declaration.
pub(crate) fn report_picture_hash(
    report: &mut Report,
    info: &mut Value,
    session: &AnalysisSession,
    target: Target,
    frame: &DecodedVideoFrame,
    side: Option<&str>,
) {
    let Some(check) = &frame.picture_hash else {
        return;
    };
    info["picture_hash"] = picture_hash(check);
    if check.is_verified() {
        return;
    }
    let code = match check {
        PictureHashCheck::Frame { .. } | PictureHashCheck::Compared { .. } => {
            "picture_hash_mismatch"
        }
        PictureHashCheck::Unsupported { .. } => "picture_hash_unsupported",
        PictureHashCheck::Invalid(_) => "picture_hash_invalid",
        PictureHashCheck::Incomplete(_) => "picture_hash_incomplete",
        PictureHashCheck::Limit(_) => "picture_hash_budget_exceeded",
    };
    let record = target
        .display
        .and_then(|id| session.display_clock_record(id))
        .unwrap_or(target.record);
    let mut detail = json!({"code":code, "record":record,
        "origin_record":target.origin(session), "trigger_record":target.record,
        "picture":target.picture.map(|id|id.0), "display":target.display.map(|id|id.0)});
    if let Some(side) = side {
        detail["side"] = side.into();
    }
    report.partial(detail);
}

pub(super) fn run(
    s: &AnalysisSession,
    target: Target,
    q: &Request,
    input: &InputArgs,
    strict: bool,
) -> Result<Report, ProbeError> {
    let (frame, damage) = decode(s, target)?;
    let command = match q.operation {
        Operation::Frame => "video.frame",
        Operation::Blocks => "video.blocks",
        Operation::Motion => "video.motion",
        Operation::Histogram => "video.histogram",
        Operation::Pixel => "video.pixel",
        Operation::Trace => "video.trace",
        Operation::Refs => unreachable!("handled by reference index"),
    };
    let mut report = target.report(s, command);
    let mut info = json!({"width":frame.width(),"height":frame.height(),"source_bit_depth":frame.source_bit_depth(),
        "preview_bit_depth":8,"layout":frame.layout(),"matrix":frame.matrix().map(|m|format!("{m:?}")),
        "color":{"coded":frame.color.coded(),"container":frame.color.container(),
            "effective":frame.color.effective(),"conflict":frame.color.conflicting(),"mapping":frame.mapping()},
        "pts_us":target.pts_us(s),
        "picture_output":target.picture.and_then(|id|s.presentation().picture(id)).map(|p|p.output),
        "geometry":frame.blocks.as_ref().map(|b|b.picture_geometry())});
    if let Some(error) = &frame.block_error {
        info["block_error"] = json!({"record":error.frame_id(),"stage":error.stage(),
            "reason":error.diagnostic().map(|reason|reason.code())});
    }
    report_picture_hash(&mut report, &mut info, s, target, &frame, None);
    let allow_write = !strict
        || (damage.is_none()
            && frame
                .picture_hash
                .as_ref()
                .is_none_or(PictureHashCheck::is_verified));
    if let Some(reason) = damage {
        if !matches!(q.operation, Operation::Frame | Operation::Histogram) {
            return Err(reason.into());
        }
        report
            .partial(json!({"code":"corrupted","record":reason.frame_id(),"stage":reason.stage()}));
    }
    if let Some((x, y)) = q.xy {
        if x >= frame.width() || y >= frame.height() {
            return Err(ProbeError::Usage("--xy outside the visible picture"));
        }
        report.selection["xy"] = json!([x, y]);
    }
    match q.operation {
        Operation::Frame => {
            if q.output.is_some() {
                if frame.matrix().is_none() {
                    return Err(ProbeError::Unavailable(
                        "pixel channel declarations do not define an RGB image",
                    ));
                }
                report.data["written"] = false.into();
            }
            if let Some(path) = &q.output
                && allow_write
            {
                let mut png = Vec::new();
                PngEncoder::new(&mut png).write_image(
                    &frame
                        .to_rgba(ChannelView::Rgb)
                        .ok_or(ProbeError::Unavailable(
                            "pixel channel declarations do not define an RGB image",
                        ))?,
                    frame.width(),
                    frame.height(),
                    ExtendedColorType::Rgba8,
                )?;
                analyzer_core::export::write_export(
                    path,
                    &png,
                    &input.paths(),
                    analyzer_core::export::ExistingFile::Reject,
                )?;
                report.data["written"] = true.into();
                report.data["png_bytes"] = png.len().into();
            }
        }
        Operation::Histogram => {
            let h = frame.yuv_histogram();
            // The six high bits select the same bin at either precision.
            let color = frame.layout() != analyzer_playback::PlaneLayout::Monochrome;
            report.data = json!({"bin_width":4,"native_bin_width":h.bin_width,"y":h.y_bins.as_slice(),
                "cb":color.then_some(h.u_bins.as_slice()),
                "cr":color.then_some(h.v_bins.as_slice())});
        }
        Operation::Blocks | Operation::Motion => {
            if let Some(error) = &frame.block_error {
                return Err(error.clone().into());
            }
            let blocks = frame.blocks.as_ref().ok_or(ProbeError::Unavailable(
                "decoder did not capture a block map",
            ))?;
            let plane = q.component.unwrap_or_default();
            let component = analyzer_playback::reconstruction::Component::from(plane);
            if blocks.independent_planes().is_some() {
                report.selection["component"] = json!(plane);
            } else if component != analyzer_playback::reconstruction::Component::Y {
                return Err(ProbeError::Unavailable(
                    "picture has no independent component grid",
                ));
            }
            let map = blocks.for_component(component);
            if let Some(units) = map.coding_units() {
                let motion = q.operation == Operation::Motion;
                let mut geometric = false;
                let mut missing = false;
                let project = |(cu, point): (CodingUnit, Option<(u32, u32)>)| {
                    let cell = point.and_then(|(x, y)| units.subblock_at(x, y));
                    geometric |= cu.motion == SpatialMotion::Geometric;
                    missing |= cu.motion == SpatialMotion::Subblock && cell.is_none();
                    coding_unit(cu, cell)
                };
                report.data = if let Some((x, y)) = q.xy {
                    let cu = units
                        .at(x, y)
                        .ok_or(ProbeError::Unavailable("no coding unit at this location"))?;
                    q.page.collect_with([(cu, q.xy)], project)
                } else {
                    let crop = map.picture_geometry().crop;
                    let rows = units.visible().flat_map(|cu| coding_rows(cu, crop, motion));
                    q.page.collect_with(rows, project)
                };
                if motion && geometric {
                    report.partial(json!({"code":"non_uniform_spatial_motion"}));
                }
                if motion && missing {
                    report.partial(json!({"code":"unverified_subblock_motion"}));
                }
            } else if let Some(leaves) = map.av2_blocks() {
                super::av2::rows(leaves, q, &mut report)?;
            } else {
                report.data = block_rows(map, q)?;
            }
        }
        Operation::Pixel | Operation::Trace => {
            super::samples::probe(s, target, &frame, q, &mut report)?
        }
        Operation::Refs => unreachable!("handled by reference index"),
    }
    report.data["frame"] = info;
    Ok(report)
}

pub(super) fn vector(v: Displacement) -> Value {
    json!({"delta":v.delta,"denominator":v.denominator.get()})
}

fn spatial(mv: SpatialTranslation) -> Value {
    let mut row = json!({"slot":mv.slot, "reference":mv.source.frame_id(), "poc":mv.poc,
        "delta":[mv.dx_16,mv.dy_16],"denominator":16});
    if let analyzer_core::ReferenceSource::Generated { poc } = mv.source {
        row["generated_poc"] = poc.into();
    }
    row
}

// Only the motion listing expands a subblock CU. Skip cropped cells before
// paginating, and defer vector lookup and JSON construction to this page.
fn coding_rows(
    cu: CodingUnit,
    crop: BlockRect,
    motion: bool,
) -> impl Iterator<Item = (CodingUnit, Option<(u32, u32)>)> {
    let r = cu.coded_rect;
    let side = SpatialSubblock::SIDE;
    let expand = motion && cu.motion == SpatialMotion::Subblock;
    let columns = r.width / side;
    let count = if expand {
        columns * (r.height / side)
    } else {
        1
    };
    (0..count).filter_map(move |i| {
        if !expand {
            return Some((cu, None));
        }
        let x = r.x + (i % columns) * side;
        let y = r.y + (i / columns) * side;
        (x + side > crop.x
            && x < crop.x + crop.width
            && y + side > crop.y
            && y < crop.y + crop.height)
            .then_some((
                cu,
                Some((x.saturating_sub(crop.x), y.saturating_sub(crop.y))),
            ))
    })
}

pub(super) fn coding_unit(cu: CodingUnit, cell: Option<SpatialSubblock>) -> Value {
    let (kind, vectors) = match cu.motion {
        SpatialMotion::NotInter => ("not_inter", [None; 2]),
        SpatialMotion::Translational(vectors) => ("translational", vectors),
        SpatialMotion::Geometric => ("geometric", [None; 2]),
        SpatialMotion::Subblock => ("subblock", cell.map_or([None; 2], |c| c.vectors)),
    };
    let mut row = json!({"rect":cu.rect,"unit":cu.rect,"coded_rect":cu.coded_rect,
        "grid":cu.ctu,"address":cu.ctu_address,"unit_id":cu.unit_id,"slice":cu.slice_index,
        "mode":cu.mode.label(),"qp_y":cu.qp_y,"slice_qp_y":cu.slice_qp_y,
        "skip":cu.skip,"merge":cu.merge,"intra_mode":cu.intra_mode,
        "cu_act_enabled_flag":cu.cu_act_enabled_flag,"mts_idx":cu.mts_idx,
        "qt_depth":cu.qt_depth,"mtt_depth":cu.mtt_depth,
        "motion":kind,"motion_stage":"spatial_pre_dmvr",
        "l0":vectors[0].map(spatial),"l1":vectors[1].map(spatial)});
    if let Some(cell) = cell {
        row["motion_rect"] = json!(cell.rect);
        row["motion_coded_rect"] = json!(cell.coded_rect);
    }
    row
}

fn motion(v: Option<MotionVector>) -> Value {
    let Some(v) = v else { return Value::Null };
    let mut result = json!({"delta":v.display_delta(),"denominator":4,"slot":v.slot()});
    if let Some(field) = v.field {
        result["field"] = json!({"source":field.source,"target":field.target,"ref_idx":v.ref_idx,"delta":[v.dx,v.dy],"denominator":4});
    }
    result
}

fn bounds(map: &BlockMap, point: (u32, u32), motion: bool) -> Option<(BlockRect, SampleRows)> {
    let (x, y) = point;
    if let Some(grid) = map.motion_grid() {
        return if motion {
            let p = grid.prediction_at(x, y)?;
            Some((p.cell, p.rows))
        } else {
            let b = grid.at(x, y)?;
            Some((b.unit, b.evidence.rows))
        };
    }
    if motion {
        Some((map.regions()?.layout(point)?.prediction, SampleRows::Frame))
    } else {
        Some((map.region_at(x, y)?.rect, SampleRows::Frame))
    }
}

fn row(map: &BlockMap, point: (u32, u32), rect: BlockRect) -> Value {
    let (x, y) = point;
    if let Some(b) = map.at(x, y) {
        let e = b.evidence;
        return json!({"rect":rect,"grid":b.grid,"address":b.address,"unit":b.unit,"sample_rows":e.rows,
            "slice":b.slice_index,"mode":format!("{:?}",b.mode),"qp_y":b.qp_y,"slice_qp_y":b.slice_qp_y,
            "l0":motion(b.motion[0]),"l1":motion(b.motion[1]),"entropy":e.entropy,
            "tile":e.tile,"slice_group":e.slice_group,"colour_plane_id":e.colour_plane.map(|c|c as u8),"intra_mode":e.intra_mode,"transform_size":e.transform_size,
            "luma_coded":e.luma_coded,"unit_id":map.region_at(x,y).and_then(|r|r.unit)});
    }
    let region = map.region_at(x, y);
    let mut row =
        json!({"rect":rect,"index":region.map(|r|r.index),"unit_id":region.and_then(|r|r.unit)});
    if let Some(probe) = map.regions() {
        row["origin"] = json!(probe.origin(point.into()));
        if let Some(layout) = probe.layout(point) {
            row["prediction"] = json!(layout.prediction);
            row["transform"] = json!(layout.transform);
        }
        if let Some(detail) = probe.details(point) {
            row["picture"] = detail.picture.0.into();
            row["mode"] = detail.mode.into();
            row["fields"] = json!(detail.fields);
            row["slots"] = json!(
                detail
                    .slots
                    .iter()
                    .map(|slot| json!({"slot":slot.name,
                "before":slot.before.map(|p|p.0),"after":slot.after.map(|p|p.0),
                "motion":slot.motion.map(vector)}))
                    .collect::<Vec<_>>()
            );
        }
        let mut vectors = Vec::new();
        probe.visit_motion(point, &mut |v| vectors.push(vector(v)));
        row["vectors"] = Value::Array(vectors);
    }
    row
}

/// Follow the actual clipped partition boundaries, including mixed-size
/// rows and cropped cells. Emit a rectangle once, at its top-left corner.
fn block_rows(map: &BlockMap, q: &Request) -> Result<Value, ProbeError> {
    let motion = q.operation == Operation::Motion;
    let missing =
        || ProbeError::Unavailable("no verified coding or motion region at this location");
    if let Some(point) = q.xy {
        let (rect, _) = bounds(map, point, motion).ok_or_else(missing)?;
        return Ok(q.page.collect([row(map, point, rect)]));
    }
    let size = map.picture_geometry().crop;
    let (mut y, mut seen) = (0, 0usize);
    let mut rows = Vec::new();
    while y < size.height {
        let mut next_y = size.height;
        let mut x = 0;
        while x < size.width {
            let (rect, grid) = bounds(map, (x, y), motion).ok_or_else(missing)?;
            let end_x = rect.x.checked_add(rect.width).ok_or_else(missing)?;
            let end_y = rect.y.checked_add(rect.height).ok_or_else(missing)?;
            if rect.x > x || rect.y > y || end_x <= x || end_y <= y {
                return Err(missing());
            }
            if rect.y == y && rect.x == x {
                if seen >= q.page.cursor {
                    if rows.len() == q.page.limit as usize {
                        return Ok(json!({"rows":rows,"next_cursor":seen}));
                    }
                    rows.push(row(map, (x, y), rect));
                }
                seen += 1;
            }
            // Enter the other field before skipping past the pair. In a
            // mixed row an earlier column can have forced a shorter step.
            let step = if grid == SampleRows::TopField && rect.y == y {
                y + 1
            } else {
                end_y
            };
            next_y = next_y.min(step);
            x = end_x;
        }
        y = next_y;
    }
    Ok(json!({"rows":rows,"next_cursor":null}))
}
