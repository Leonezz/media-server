//! Selected-slice observer over the pinned rusty_h265 traversal. All storage
//! belongs to this call. Only the requested PU emits candidates and weights.

use analyzer_core::model::{BlockRect, MotionVector};
use analyzer_playback::{
    prediction::{
        Amvp, CandidateOrigin, Collocated, Decision, MergeCandidate, PredictionUnit, Weight,
        Weighting,
    },
    reconstruction::{FilterSettings, SaoMerge, Scan, Transform, TransformKind},
};
use rusty_h265::{
    ctu::{PartMode, SliceInputs},
    decoder::{CurrentPicture, FilterScratch},
    filters::apply_in_loop_filters,
    frame::Plane,
    itx::TransformKind as Inverse,
    slice::SliceHeader,
    tables::ScanSet,
};

use crate::{
    prediction::Capture,
    reconstruction::{ReconstructionCapture, samples},
};

// Keep imported decoder code close to its upstream formatting for updates.
#[allow(clippy::collapsible_if, clippy::needless_range_loop, clippy::too_many_arguments)]
#[rustfmt::skip]
#[path = "../../vendor/rusty_h265/ctu.rs"]
mod ctu;
#[rustfmt::skip]
#[path = "../../vendor/rusty_h265/filters.rs"]
mod filters;
#[rustfmt::skip]
#[path = "../../vendor/rusty_h265/mcscratch.rs"]
mod mcscratch;

pub(super) fn decode(
    inputs: SliceInputs<'_>,
    range: bool,
    capture: &mut Capture,
) -> rusty_h265::Result<()> {
    let probe = Probe {
        capture,
        active: false,
        merge: None,
        amvp: [None; 2],
        temporal: Vec::new(),
    };
    if range {
        ctu::SliceDecoder::<true>::new(inputs, probe)?.decode()
    } else {
        ctu::SliceDecoder::<false>::new(inputs, probe)?.decode()
    }
}

struct Probe<'a> {
    capture: &'a mut Capture,
    active: bool,
    merge: Option<Decision>,
    amvp: [Option<Amvp>; 2],
    temporal: Vec<Collocated>,
}

/// The pinned backend has one public entry point and two independent
/// picture gates. Run each enabled kernel once on the real picture, keeping
/// the precomputed edge strengths, offsets and bypass map intact. Only a
/// traced picture with both stages needs a temporary copy of the CTU flags.
pub(super) fn filter_picture(
    cur: &mut CurrentPicture,
    scratch: &mut FilterScratch,
    capture: &mut Capture,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(), crate::errors::VideoIssue> {
    for (c, plane) in cur.pic.planes.iter().enumerate() {
        capture.pre_filter(c, &plane.data, plane.stride);
    }
    let flags = &mut cur.state.ctb_filter;
    let picture_deblock = flags.iter().any(|f| !f.deblock_disabled);
    let picture_sao = cur.sps.sao_enabled && flags.iter().any(|f| f.sao_luma || f.sao_chroma);
    let saved = (picture_deblock && picture_sao).then(|| {
        let saved = flags.clone();
        for f in flags {
            f.sao_luma = false;
            f.sao_chroma = false;
        }
        saved
    });
    if picture_deblock {
        super::inputs::deblock(cur, scratch, &mut capture.inputs);
    }
    for (c, plane) in cur.pic.planes.iter().enumerate() {
        capture.filters.deblocked(c, &plane.data, plane.stride);
    }
    if cancelled() {
        if let Some(original) = saved {
            cur.state.ctb_filter = original;
        }
        return Err(crate::errors::VideoIssue::Cancelled);
    }

    if let Some(original) = &saved {
        for (f, &params) in cur.state.ctb_filter.iter_mut().zip(original) {
            *f = params;
            f.deblock_disabled = true;
        }
    }
    if picture_sao {
        super::inputs::sao(cur, &mut capture.inputs);
        apply_in_loop_filters(cur, scratch);
    }
    if let Some(original) = saved {
        cur.state.ctb_filter = original;
    }
    for (c, plane) in cur.pic.planes.iter().enumerate() {
        capture.filters.after_sao(c, &plane.data, plane.stride);
    }
    capture.filters.settings = Some(FilterSettings::Adaptive {
        picture_deblock,
        picture_sao,
        merge: capture.filters.sao_merge,
    });
    Ok(())
}

/// The decoder clears only a bounding box in its reusable coefficient buffer.
/// Collect actual signed writes into fresh storage for just the selected TU.
struct Coefficients {
    rect: BlockRect,
    scan: Scan,
    scan_to_raster: Vec<u16>,
    qp: Option<i32>,
    levels: Vec<i32>,
    dequantized: Option<Vec<i32>>,
    before_modification: Option<Vec<i32>>,
}

impl Coefficients {
    fn new(rect: BlockRect, index: usize, order: &ScanSet, qp: Option<i32>) -> Self {
        let n = rect.width as usize;
        let mut scan_to_raster = Vec::with_capacity(n * n);
        for &(sx, sy) in order.sb {
            for &(x, y) in order.pos {
                let row = 4 * usize::from(sy) + usize::from(y);
                let col = 4 * usize::from(sx) + usize::from(x);
                scan_to_raster.push((row * n + col) as u16);
            }
        }
        Self {
            rect,
            scan: [Scan::Diagonal, Scan::Horizontal, Scan::Vertical][index],
            scan_to_raster,
            qp,
            levels: vec![0; n * n],
            dequantized: qp.map(|_| vec![0; n * n]),
            before_modification: None,
        }
    }

    fn write(&mut self, index: usize, level: i32, scaled: i32) {
        self.levels[index] = level;
        if let Some(values) = &mut self.dequantized {
            values[index] = scaled;
        }
    }

    fn record(
        self,
        capture: &mut ReconstructionCapture,
        c: usize,
        inverse: Inverse,
        plane: &Plane,
        dc: Option<u16>,
        residual: &[i32],
    ) {
        let kind = match inverse {
            Inverse::Dct => TransformKind::Dct,
            Inverse::Dst => TransformKind::Dst,
            Inverse::Skip => TransformKind::TransformSkip,
            Inverse::Bypass => TransformKind::TransquantBypass,
        };
        // Constant intra prediction may go straight into add_residual_const.
        let predictor = match dc {
            Some(value) => vec![value; residual.len()],
            None => samples(&plane.data, plane.stride, self.rect),
        };
        capture.coded(
            c,
            self.rect,
            Transform {
                kind,
                qp: self.qp,
                scan: self.scan,
                scan_to_raster: self.scan_to_raster,
                levels: self.levels,
                dequantized: self.dequantized,
                before_modification: self.before_modification,
            },
            None,
            predictor,
            residual.to_vec(),
        );
    }
}

fn partition(mode: PartMode) -> &'static str {
    use PartMode::*;
    match mode {
        Part2Nx2N => "2N×2N",
        Part2NxN => "2N×N",
        PartNx2N => "N×2N",
        PartNxN => "N×N",
        Part2NxnU => "2N×nU",
        Part2NxnD => "2N×nD",
        PartnLx2N => "nL×2N",
        PartnRx2N => "nR×2N",
    }
}

fn weights(sh: &SliceHeader, motion: [Option<MotionVector>; 2]) -> Weighting {
    let Some(table) = &sh.pred_weight else {
        return Weighting::Default;
    };
    Weighting::Explicit(std::array::from_fn(|list| {
        let index = motion[list]?.ref_idx as usize;
        let entry = [&table.l0, &table.l1][list].get(index)?;
        let chroma = |i: usize| Weight {
            weight: entry.chroma_weight[i],
            offset: entry.chroma_offset[i],
            log2_denom: table.chroma_log2_weight_denom as u8,
        };
        Some([
            Weight {
                weight: entry.luma_weight,
                offset: entry.luma_offset,
                log2_denom: table.luma_log2_weight_denom as u8,
            },
            chroma(0),
            chroma(1),
        ])
    }))
}

impl Probe<'_> {
    fn intra(
        &mut self,
        area: BlockRect,
        part: usize,
        shape: PartMode,
        mode: u8,
        candidates: [u8; 3],
        selected: Option<usize>,
    ) {
        if self.capture.contains(area) {
            self.capture.intra(
                area,
                part,
                partition(shape),
                Decision::Intra {
                    mode,
                    most_probable: candidates.to_vec(),
                    selected,
                },
            );
        }
    }

    fn begin(&mut self, area: BlockRect) {
        self.merge = None;
        self.amvp = [None; 2];
        self.temporal.clear();
        self.active = self.capture.contains(area);
    }

    fn finish(
        &mut self,
        area: BlockRect,
        part: usize,
        shape: PartMode,
        pu: ctu::PuMv,
        sh: &SliceHeader,
    ) {
        if !std::mem::take(&mut self.active) {
            return;
        }
        let motion = vectors(pu);
        let decision = self.merge.take().unwrap_or(Decision::Amvp(self.amvp));
        self.capture.record(PredictionUnit {
            rect: area,
            partition: partition(shape),
            index: part,
            sub_index: None,
            decision,
            motion,
            weighting: weights(sh, motion),
            collocated: std::mem::take(&mut self.temporal),
        });
    }

    fn merge(
        &mut self,
        selected: usize,
        candidates: &[ctu::PuMv],
        origins: &[CandidateOrigin],
        suppressed_l1: bool,
    ) {
        if self.active {
            self.merge = Some(Decision::Merge {
                selected,
                candidates: candidates
                    .iter()
                    .zip(origins)
                    .map(|(&c, &origin)| MergeCandidate {
                        origin,
                        motion: vectors(c),
                    })
                    .collect(),
                suppressed_l1,
            });
        }
    }
}

fn vectors(pu: ctu::PuMv) -> [Option<MotionVector>; 2] {
    std::array::from_fn(|list| {
        (pu.flags & (1 << list) != 0).then(|| MotionVector {
            dx: pu.mv[list][0] as i16,
            dy: pu.mv[list][1] as i16,
            ref_idx: pu.ref_idx[list] as u8,
        })
    })
}
