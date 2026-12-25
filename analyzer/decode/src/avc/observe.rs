//! Translate confirmed codec observations. Prediction, input selection and
//! filtering all take place in codec-h264, including for unobserved pictures.

use analyzer_core::FrameId;
use analyzer_playback::{
    dependencies::{InputKind, ReadRole, SampleRead},
    prediction::{
        Collocated, Decision, MotionMethod, Neighbor, NeighborPredictor, PredictionUnit,
        PredictorRule, TemporalScale, Weight, Weighting,
    },
    reconstruction::{
        DcGroup, FilterRegion, FilterSettings, ReconstructionBlock, ResidualSource, Scan,
        Transform, TransformKind,
    },
};
use codec_h264::decode::{self, DecodedPicture, Method, Mode, Role, Rule, Source, Unit};

use super::blocks::{geometry, rect, sampling, vector};
use crate::{errors::VideoIssue, prediction::Capture};

fn partition(unit: &Unit, mode: Mode) -> &'static str {
    let (w, h) = (unit.rect.width, unit.rect.height);
    match unit.method {
        Method::Pcm => "I PCM",
        Method::Intra { .. } => match w {
            4 => "Intra 4×4",
            8 => "Intra 8×8",
            _ => "Intra 16×16",
        },
        Method::Inter => match (w, h) {
            (16, 16) => "Inter 16×16",
            (16, 8) => "Inter 16×8",
            (8, 16) => "Inter 8×16",
            (8, 8) => "Inter 8×8",
            (8, 4) => "Inter 8×4",
            (4, 8) => "Inter 4×8",
            _ => "Inter 4×4",
        },
        Method::Skip { .. } => "P Skip",
        Method::SpatialDirect { .. } | Method::TemporalDirect => match (mode, w) {
            (Mode::Skip, 8) => "B Skip · 8×8 inference",
            (Mode::Skip, _) => "B Skip · 4×4",
            (_, 8) => "B Direct · 8×8 inference",
            _ => "B Direct · 4×4",
        },
    }
}

fn prediction(unit: &Unit, mode: Mode, rows: decode::Rows) -> Result<PredictionUnit, VideoIssue> {
    let avc = |kind| Decision::NeighborPrediction {
        kind,
        lists: std::array::from_fn(|list| {
            unit.predictors[list].map(|p| NeighborPredictor {
                neighbors: p.neighbours.map(|n| {
                    n.map(|n| Neighbor {
                        position: n.position,
                        motion: n.motion.map(|m| vector(rows, m)),
                    })
                }),
                rule: match p.rule {
                    Rule::Directional(i) => PredictorRule::Directional(i),
                    Rule::UniqueMatch(i) => PredictorRule::UniqueMatch(i),
                    Rule::Left => PredictorRule::Left,
                    Rule::Median => PredictorRule::Median,
                    Rule::NoNeighbours => PredictorRule::NoNeighbors,
                    Rule::SkipZero => PredictorRule::SkipZero,
                    Rule::DirectZero => PredictorRule::DirectZero,
                },
                predictor: p.vector,
                difference: unit.motion[list].and_then(|m| m.difference),
            })
        }),
    };
    let decision = match unit.method {
        Method::Pcm => Decision::Pcm,
        Method::Intra {
            mode,
            predicted,
            remaining,
        } => Decision::Intra {
            mode,
            selected: (predicted.is_some() && remaining.is_none()).then_some(0),
            most_probable: predicted.into_iter().collect(),
        },
        Method::Inter => avc(MotionMethod::Inter),
        Method::Skip { forced_zero } => avc(MotionMethod::Skip { forced_zero }),
        Method::SpatialDirect {
            zero_fallback,
            col_zero,
        } => avc(MotionMethod::SpatialDirect {
            zero_fallback,
            col_zero,
        }),
        Method::TemporalDirect => avc(MotionMethod::TemporalDirect),
    };
    let weighting = match unit.weighting {
        decode::Weighting::Default => Weighting::Default,
        decode::Weighting::Implicit(w) => Weighting::Implicit(w),
        decode::Weighting::Explicit(w) => Weighting::Explicit(w.map(|list| {
            list.map(|planes| {
                planes.map(|v| Weight {
                    weight: v.weight,
                    offset: v.offset,
                    log2_denom: v.denominator,
                })
            })
        })),
    };
    let mut collocated = Vec::new();
    if let Some(col) = unit.collocated {
        collocated.push(Collocated {
            list: 1,
            index: 0,
            position: col.position,
            motion: col.motion.map(|(list, m)| (list, vector(col.rows, m))),
            reference_poc: col
                .reference_poc
                .map(i32::try_from)
                .transpose()
                .map_err(|_| "AVC collocated POC outside the supported range")?,
            scaling: col.scale.map(|s| TemporalScale {
                td: s.td,
                tb: s.tb,
                factor: s.factor,
            }),
            predictor: None,
        });
    }
    Ok(PredictionUnit {
        rect: rect(unit.rect),
        partition: partition(unit, mode),
        index: usize::from(unit.index),
        sub_index: unit.sub_index.map(usize::from),
        decision,
        motion: unit.motion.map(|m| m.map(|v| vector(rows, v))),
        weighting,
        collocated,
    })
}

fn input(source: Source, rows: decode::Rows) -> Result<InputKind, VideoIssue> {
    Ok(match source {
        Source::Intra {
            block,
            mode,
            default,
        } => InputKind::Intra {
            block: sampling(rows)
                .display_rect(rect(block))
                .ok_or("AVC prediction bounds outside the picture")?,
            mode,
            default_value: default,
        },
        Source::Inter {
            list,
            picture,
            geometry: g,
            motion,
            phase,
            denominator,
            interpolated,
        } => InputKind::Inter {
            list,
            slot: usize::from(motion.slot(rows)),
            frame: FrameId(picture),
            geometry: geometry(g),
            motion_qpel: motion.vector,
            phase,
            denominator,
            interpolated: i32::from(interpolated),
            fractional_bits: 0,
            before_filter: false,
        },
        Source::Deblock {
            vertical,
            edge,
            order,
            strength,
            before,
            after,
        } => InputKind::Deblock {
            vertical,
            edge,
            order,
            strength,
            before,
            after,
        },
    })
}

fn read(r: decode::Read) -> SampleRead {
    SampleRead {
        at: r.at,
        value: r.value,
        extended_from: r.extended_from,
        role: match r.role {
            Role::Full => ReadRole::IntegerSample,
            Role::Horizontal(v) => ReadRole::HorizontalTap(v),
            Role::Vertical(v) => ReadRole::VerticalTap(v),
            Role::Diagonal(v) => ReadRole::DiagonalTap(v),
            Role::Shared(v) => ReadRole::SharedRow(v),
            Role::Bilinear(v) => ReadRole::Fir(v),
            Role::LoadedOnly => ReadRole::LoadedOnly,
            Role::Top => ReadRole::Top,
            Role::Left => ReadRole::Left,
            Role::Corner => ReadRole::Corner,
            Role::Kernel => ReadRole::Kernel,
        },
    }
}

fn widen(v: Vec<u8>) -> Vec<u16> {
    v.into_iter().map(u16::from).collect()
}

fn reconstruction(
    plane: decode::PlaneSample,
    mode: Mode,
    rows: decode::Rows,
) -> ReconstructionBlock {
    let source = match plane.transform {
        Some(t) => ResidualSource::Coded(Box::new(Transform {
            kind: if t.bypass {
                TransformKind::TransquantBypass
            } else {
                TransformKind::Integer("AVC")
            },
            qp: (!t.bypass).then_some(i32::from(t.qp)),
            scan: if rows.field() {
                Scan::Named(if t.interleaved {
                    "AVC field · CAVLC 8×8"
                } else {
                    "AVC field"
                })
            } else if t.interleaved {
                Scan::Interleaved
            } else {
                Scan::Zigzag
            },
            scan_to_raster: widen(t.scan_to_raster),
            levels: t.levels,
            dequantized: t.dequantized,
            before_modification: t.before_dpcm,
        })),
        None if mode == Mode::Pcm => ResidualSource::Pcm,
        None if mode == Mode::Skip => ResidualSource::Skip,
        None => ResidualSource::Uncoded,
    };
    ReconstructionBlock {
        rect: rect(plane.rect),
        source,
        dc: plane.dc.map(|d| DcGroup {
            columns: d.columns,
            scan_to_raster: widen(d.scan_to_raster),
            levels: d.levels,
            hadamard: d.hadamard,
            dequantized: d.scaled,
            selected: d.selected,
        }),
        predictor: plane.prediction,
        residual: plane.residual,
        pre_filter: plane.pre_filter,
    }
}

pub(super) fn record(
    capture: &mut Capture,
    picture: &mut DecodedPicture,
) -> Result<(), VideoIssue> {
    let info = picture
        .slices
        .get(capture.slice)
        .ok_or("Missing AVC observation slice")?;
    let plane = info.colour_plane_id.map(usize::from);
    let observation = picture
        .observations
        .get_mut(plane.unwrap_or(0))
        .filter(|o| o.colour_plane_id == info.colour_plane_id)
        .ok_or("Missing AVC plane observation")?;
    let sample = observation
        .sample
        .take()
        .ok_or("Missing AVC point observation")?;
    let mb = observation
        .blocks
        .as_ref()
        .and_then(|b| picture.pixels.geometry.macroblock_at(b, sample.point))
        .ok_or("Missing selected AVC macroblock")?;
    if sample.point != capture.display
        || sampling(sample.rows) != capture.rows
        || mb.address != sample.address
        || mb.slice_index as usize != capture.slice
    {
        return Err("AVC point observation belongs to a different slice".into());
    }
    capture.origin = sample.origin;
    let filter = info.filter;
    capture.filters.settings = Some(FilterSettings::SliceOffsets {
        disable_idc: filter.disable_idc,
        alpha_c0: filter.alpha_c0,
        beta: filter.beta,
    });
    let mut unit = prediction(&sample.unit, mb.mode, sample.rows)?;
    if let Some(c) = plane
        && let Weighting::Explicit(lists) = unit.weighting
    {
        unit.weighting = Weighting::ExplicitPlane {
            component: analyzer_playback::reconstruction::Component::ALL[c],
            lists: lists.map(|w| w.map(|weights| weights[0])),
        };
    }
    capture.record(unit);
    for (index, mut p) in sample.planes.into_iter().enumerate() {
        let c = plane.unwrap_or(index);
        for group in p.inputs.drain(..) {
            capture.inputs.record(
                c,
                input(group.source, sample.rows)?,
                group.reads.into_iter().map(read).collect(),
            );
        }
        let window = std::mem::take(&mut p.filter);
        capture.filters.regions[c] = FilterRegion {
            rect: rect(window.rect),
            pre_filter: window.before,
            deblocked: window.after,
            after_sao: None,
        };
        capture
            .reconstruction
            .record(c, reconstruction(p, mb.mode, sample.rows));
    }
    Ok(())
}
