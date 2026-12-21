//! Probe a single partition before its predictors are overwritten. Share the
//! public backend DPB, entropy decoders, picture state and pixel primitives.

use analyzer_core::model::{BlockRect, MotionVector};
use analyzer_playback::{
    prediction::{
        Collocated, Decision, MotionMethod, Neighbor, NeighborPredictor, PredictionUnit,
        PredictorRule, TemporalScale, Weight, Weighting,
    },
    reconstruction::{DcGroup, FilterSettings, ResidualSource, Scan, Transform, TransformKind},
};
use h264r_common::{
    frame::FrameBuf,
    inter::{WeightParam, implicit_weights},
    params::Pps,
    tables::scan::{ZIGZAG_4X4, ZIGZAG_8X8},
};
use h264r_decoder::{
    dpb::{Dpb, DpbPicture, RefStatus},
    mb::PictureState as Decoded,
    slice::{SliceHeader, SliceType},
};

use crate::{
    prediction::{Capture, rect},
    reconstruction::samples,
};

#[rustfmt::skip]
#[path = "../../vendor/h264r-decoder/mb/mod.rs"]
pub(super) mod mb;
#[rustfmt::skip]
#[path = "../../vendor/h264r-decoder/cabac_mb/mod.rs"]
pub(super) mod cabac_mb;
#[rustfmt::skip]
#[path = "../../vendor/h264r-decoder/cabac_b.rs"]
mod cabac_b;

pub(super) struct Probe<'a> {
    pub(super) capture: &'a mut Capture,
    pub(super) references: &'a std::collections::BTreeMap<i64, super::reconstruct::ReferenceInfo>,
    cabac: bool,
    dc: [Option<DcGroup>; 3],
}

impl<'a> Probe<'a> {
    pub fn new(
        capture: &'a mut Capture,
        cabac: bool,
        references: &'a std::collections::BTreeMap<i64, super::reconstruct::ReferenceInfo>,
    ) -> Self {
        Self {
            references,
            capture,
            cabac,
            dc: [const { None }; 3],
        }
    }

    /// DC is decoded once for the macroblock. Its outputs feed the individual
    /// 4×4 blocks in raster order, independent of the luma block visit order.
    fn dc_group(
        &mut self,
        c: usize,
        mb_x: usize,
        mb_y: usize,
        levels: &[i32],
        hadamard: &[i32],
        dequantized: &[i32],
    ) {
        if !self.capture.contains(rect(mb_x * 16, mb_y * 16, 16, 16)) {
            return;
        }
        let (x, y) = self.capture.point;
        let (scan_to_raster, selected) = if c == 0 {
            (
                ZIGZAG_4X4.map(u16::from).to_vec(),
                (y % 16 / 4) * 4 + (x % 16 / 4),
            )
        } else {
            (vec![0, 1, 2, 3], (y % 16 / 8) * 2 + (x % 16 / 8))
        };
        self.dc[c] = Some(DcGroup {
            scan_to_raster,
            selected: selected as usize,
            levels: levels.to_vec(),
            hadamard: hadamard.to_vec(),
            dequantized: dequantized.to_vec(),
        });
    }

    fn uncoded(&mut self, c: usize, x: usize, y: usize, n: usize) {
        let capture = &mut self.capture.reconstruction;
        if capture.selected(c, x, y, n).is_some() {
            capture.uncoded(c, x, y, n, self.dc[c].take());
        }
    }

    fn uncoded_chroma(&mut self, mb_x: usize, mb_y: usize) {
        for c in 1..3 {
            self.uncoded(c, mb_x * 8, mb_y * 8, 8);
        }
    }

    fn residual(
        &mut self,
        frame: &FrameBuf,
        c: usize,
        (x, y): (usize, usize),
        qp: u8,
        [levels, dq]: [&[i32]; 2],
        residual: &[i16],
    ) {
        let n = if levels.len() == 64 { 8 } else { 4 };
        let Some(area) = self.capture.reconstruction.selected(c, x, y, n) else {
            return;
        };
        let dc = self.dc[c].take();
        let (scan, scan_to_raster) = if n == 4 {
            let start = usize::from(dc.is_some());
            (
                Scan::Zigzag,
                ZIGZAG_4X4[start..].iter().copied().map(u16::from).collect(),
            )
        } else if self.cabac {
            (Scan::Zigzag, ZIGZAG_8X8.map(u16::from).to_vec())
        } else {
            let order = (0..64)
                .map(|i| u16::from(ZIGZAG_8X8[(i % 16) * 4 + i / 16]))
                .collect();
            (Scan::Interleaved, order)
        };
        let (plane, stride) = match c {
            0 => (&frame.y, frame.y_stride()),
            1 => (&frame.u, frame.c_stride()),
            _ => (&frame.v, frame.c_stride()),
        };
        self.capture.reconstruction.coded(
            c,
            area,
            Transform {
                kind: TransformKind::Integer("AVC"),
                scan,
                scan_to_raster,
                qp: Some(i32::from(qp)),
                levels: levels.to_vec(),
                dequantized: Some(dq.to_vec()),
                before_modification: None,
            },
            dc,
            samples(plane, stride, area),
            residual.iter().copied().map(i32::from).collect(),
        );
    }

    pub fn pre_filter(&mut self, frame: &FrameBuf, state: &Decoded) {
        let (x, y) = self.capture.point;
        let (mx, my) = (x as usize / 16, y as usize / 16);
        let capture = &mut self.capture.reconstruction;
        if matches!(
            self.capture.unit.as_ref().map(|u| &u.decision),
            Some(Decision::Pcm)
        ) {
            capture.coding_unit(mx * 16, my * 16, 16, ResidualSource::Pcm);
        } else if state.mb_skip[my * state.mb_w + mx] {
            capture.coding_unit(mx * 16, my * 16, 16, ResidualSource::Skip);
        }
        self.capture.pre_filter(0, &frame.y, frame.y_stride());
        self.capture.pre_filter(1, &frame.u, frame.c_stride());
        self.capture.pre_filter(2, &frame.v, frame.c_stride());
    }

    pub fn deblocked(&mut self, frame: &FrameBuf, sh: &SliceHeader) {
        let filters = &mut self.capture.filters;
        filters.settings = Some(FilterSettings::SliceOffsets {
            disable_idc: sh.disable_deblocking_filter_idc,
            alpha_c0: sh.slice_alpha_c0_offset,
            beta: sh.slice_beta_offset,
        });
        filters.deblocked(0, &frame.y, frame.y_stride());
        filters.deblocked(1, &frame.u, frame.c_stride());
        filters.deblocked(2, &frame.v, frame.c_stride());
    }

    fn intra(&mut self, x: usize, y: usize, size: usize, index: usize, mode: u8, pred: Option<u8>) {
        let area = rect(x, y, size, size);
        if self.capture.contains(area) {
            let split = match size {
                4 => "I 4×4",
                8 => "I 8×8",
                _ => "I 16×16",
            };
            self.capture.intra(
                area,
                index,
                split,
                Decision::Intra {
                    mode,
                    most_probable: pred.into_iter().collect(),
                    // rem_intra_pred_mode skips the predicted mode.
                    selected: (pred == Some(mode)).then_some(0),
                },
            );
        }
    }

    fn pcm(&mut self, mb_x: usize, mb_y: usize) {
        self.capture
            .intra(rect(mb_x * 16, mb_y * 16, 16, 16), 0, "PCM", Decision::Pcm);
    }

    pub fn finish(
        self,
        sh: &SliceHeader,
        pps: &Pps,
        state: &Decoded,
        dpb: &Dpb,
        refs: [&[usize]; 2],
    ) {
        let Some(unit) = &mut self.capture.unit else {
            return;
        };
        if unit.motion == [None; 2] {
            return;
        }
        if let Some(t) = &sh.pred_weight_table {
            unit.weighting = Weighting::Explicit(std::array::from_fn(|list| {
                let i = unit.motion[list]?.ref_idx as usize;
                let &(y, cb, cr) = [&t.l0, &t.l1][list].get(i)?;
                let convert = |w: WeightParam, log2_denom| Weight {
                    weight: w.weight,
                    offset: w.offset,
                    log2_denom,
                };
                Some([
                    convert(y, t.luma_log2_wd),
                    convert(cb, t.chroma_log2_wd),
                    convert(cr, t.chroma_log2_wd),
                ])
            }));
        } else if sh.slice_type == SliceType::B && pps.weighted_bipred_idc == 2 {
            let pic = |list: usize| dpb.get(*refs[list].get(unit.motion[list]?.ref_idx as usize)?);
            if let (Some(a), Some(b)) = (pic(0), pic(1))
                && a.ref_status == RefStatus::ShortTerm
                && b.ref_status == RefStatus::ShortTerm
            {
                let (w0, w1) = implicit_weights(state.cur_poc, a.poc, b.poc);
                unit.weighting = Weighting::Implicit([w0.weight, w1.weight]);
            }
        }
    }
}

fn vector(index: usize, [dx, dy]: [i16; 2]) -> MotionVector {
    MotionVector {
        dx,
        dy,
        ref_idx: index as u8,
    }
}

fn collocated(
    col: &DpbPicture,
    index: usize,
    stride: usize,
    scaling: Option<TemporalScale>,
) -> Collocated {
    let motion = [
        (&col.ref_idx_l0, &col.mv_l0, &col.ref_poc_l0),
        (&col.ref_idx_l1, &col.mv_l1, &col.ref_poc_l1),
    ]
    .into_iter()
    .enumerate()
    .find_map(|(list, (slots, mvs, pocs))| {
        let slot = usize::try_from(*slots.get(index)?).ok()?;
        Some((
            (list, vector(slot, *mvs.get(index)?)),
            pocs.get(index).copied().flatten(),
        ))
    });
    Collocated {
        list: 1,
        index: 0,
        position: ((index % stride * 4) as u32, (index / stride * 4) as u32),
        motion: motion.map(|m| m.0),
        reference_poc: motion.and_then(|m| m.1),
        scaling,
        predictor: None,
    }
}

type Predictor = (([i16; 2], PredictorRule), Option<[i16; 2]>);

impl mb::PictureState<'_, '_> {
    fn predictors(
        &self,
        area: BlockRect,
        predictors: [Option<Predictor>; 2],
    ) -> [Option<NeighborPredictor>; 2] {
        use cabac_mb::{b4_avail_a, b4_avail_b, b4_avail_c_or_d};
        // AVC inspection accepts only one complete slice starting at MB 0.
        let (x, y) = (area.x as usize / 4, area.y as usize / 4);
        let cells = [
            b4_avail_a(self, x, y, 0),
            b4_avail_b(self, x, y, 0),
            b4_avail_c_or_d(self, x, y, area.width as usize / 4, 0),
        ];
        let stride = self.mb_w * 4;
        std::array::from_fn(|l| {
            let ((predictor, rule), difference) = predictors[l]?;
            let indices = [&self.ref_idx_l0, &self.ref_idx_l1][l];
            let vectors = [&self.mv_l0, &self.mv_l1][l];
            let mut neighbors = cells.map(|idx| {
                idx.map(|i| Neighbor {
                    position: ((i % stride * 4) as u32, (i / stride * 4) as u32),
                    motion: usize::try_from(indices[i])
                        .ok()
                        .map(|index| vector(index, vectors[i])),
                })
            });
            if rule == PredictorRule::SkipZero {
                // The zero shortcut reads A and B only.
                neighbors[2] = None;
            }
            Some(NeighborPredictor {
                predictor,
                rule,
                difference,
                neighbors,
            })
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn p_partition(
        &mut self,
        origin: (usize, usize),
        size: (usize, usize),
        mb_type: u32,
        index: usize,
        sub_index: Option<usize>,
        slot: u32,
        mv: [i16; 2],
        mvp: ([i16; 2], PredictorRule),
        mvd: [i16; 2],
    ) {
        let area = rect(origin.0 * 4, origin.1 * 4, size.0, size.1);
        if !self.probe.capture.contains(area) {
            return;
        }
        let partition = match mb_type {
            0 => "P 16×16",
            1 => "P 16×8",
            2 => "P 8×16",
            3 => "P 8×8",
            _ => "P 8×8 ref0",
        };
        let lists = self.predictors(area, [Some((mvp, Some(mvd))), None]);
        self.probe.capture.record(PredictionUnit {
            rect: area,
            partition,
            index,
            sub_index,
            decision: Decision::NeighborPrediction {
                kind: MotionMethod::Inter,
                lists,
            },
            motion: [Some(vector(slot as usize, mv)), None],
            weighting: Weighting::Default,
            collocated: Vec::new(),
        });
    }

    fn skip(&mut self, x: usize, y: usize, mv: [i16; 2], rule: PredictorRule) {
        let area = rect(x * 16, y * 16, 16, 16);
        if !self.probe.capture.contains(area) {
            return;
        }
        let lists = self.predictors(area, [Some(((mv, rule), None)), None]);
        self.probe.capture.record(PredictionUnit {
            rect: area,
            partition: "P Skip",
            index: 0,
            sub_index: None,
            decision: Decision::NeighborPrediction {
                kind: MotionMethod::Skip {
                    forced_zero: rule == PredictorRule::SkipZero,
                },
                lists,
            },
            motion: [Some(vector(0, mv)), None],
            weighting: Weighting::Default,
            collocated: Vec::new(),
        });
    }

    fn b_partition(
        &mut self,
        mb: (usize, usize),
        motion: [Option<(usize, [i16; 2])>; 2],
        predictors: [Option<Predictor>; 2],
        kind: MotionMethod,
        col: Option<(&DpbPicture, usize, Option<TemporalScale>)>,
        infer_8x8: bool,
    ) {
        let area = rect(mb.0 * 16, mb.1 * 16, 16, 16);
        if !self.probe.capture.contains(area) {
            return;
        }
        let lists = self.predictors(area, predictors);
        // Direct predictors use MB neighbors, but collocated motion is
        // inferred at 8×8 or 4×4 granularity. Preserve that partition even
        // when the backend coalesces equal vectors for compensation.
        let skip = self.mb_skip[mb.1 * self.mb_w + mb.0];
        let (partition, step) = match (kind, skip) {
            (MotionMethod::Inter, _) => ("B 16×16", 16),
            (
                MotionMethod::SpatialDirect {
                    zero_fallback: true,
                    ..
                },
                true,
            ) => ("B Skip · zero", 16),
            (
                MotionMethod::SpatialDirect {
                    zero_fallback: true,
                    ..
                },
                false,
            ) => ("B Direct · zero", 16),
            (_, true) if infer_8x8 => ("B Skip · 8×8 inference", 8),
            (_, false) if infer_8x8 => ("B Direct · 8×8 inference", 8),
            (_, true) => ("B Skip · 4×4 inference", 4),
            (_, false) => ("B Direct · 4×4 inference", 4),
        };
        let (x, y) = self.probe.capture.point;
        let (x, y) = (x as usize / step * step, y as usize / step * step);
        let input = col.map(|(pic, i, scale)| collocated(pic, i, self.mb_w * 4, scale));
        self.probe.capture.record(PredictionUnit {
            rect: rect(x, y, step, step),
            partition,
            index: y % 16 / 8 * 2 + x % 16 / 8,
            sub_index: (step == 4).then_some(y % 8 / 4 * 2 + x % 8 / 4),
            decision: Decision::NeighborPrediction { kind, lists },
            motion: motion.map(|m| m.map(|(slot, mv)| vector(slot, mv))),
            weighting: Weighting::Default,
            collocated: input.into_iter().collect(),
        });
    }
}
