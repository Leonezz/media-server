//! Each block's mode info (specification sections 6.4.5 to 6.4.20, with the contexts of 9.3.2): its segment, skip
//! flag, transform size, and its intra modes, or its references, inter modes, filter and motion vectors.

use super::syntax::Syntax;
use crate::decode::Vp9Error;
use crate::decode::block::{
    ALTREF_FRAME, BLOCK_8X8, DC_PRED, GOLDEN_FRAME, INTRA_FRAME, LAST_FRAME, MiInfo, Mv, NEARESTMV,
    NEARMV, NEWMV, NONE, ZEROMV,
};
use crate::decode::bool_decoder::BoolDecoder;
use crate::decode::header::{
    COMPOUND_REFERENCE, REFERENCE_MODE_SELECT, SEG_LVL_REF_FRAME, SEG_LVL_SKIP, SWITCHABLE,
    TX_MODE_SELECT,
};
use crate::decode::tables;
use crate::decode::tiles::{Block, FrameCtx};

/// The neighbours' references, as the reference contexts see them.
struct Neighbours {
    avail_u: bool,
    avail_l: bool,
    above: [i8; 2],
    left: [i8; 2],
}

impl Neighbours {
    fn of(b: &Block) -> Neighbours {
        Neighbours {
            avail_u: b.avail_u,
            avail_l: b.avail_l,
            above: b.above.map_or([INTRA_FRAME, NONE], |m| m.ref_frame),
            left: b.left.map_or([INTRA_FRAME, NONE], |m| m.ref_frame),
        }
    }
    fn above_intra(&self) -> bool {
        self.above[0] <= INTRA_FRAME
    }
    fn left_intra(&self) -> bool {
        self.left[0] <= INTRA_FRAME
    }
    fn above_single(&self) -> bool {
        self.above[1] <= INTRA_FRAME
    }
    fn left_single(&self) -> bool {
        self.left[1] <= INTRA_FRAME
    }
}

impl FrameCtx<'_> {
    fn read_skip(&mut self, d: &mut BoolDecoder, b: &Block, segment_id: u8) -> bool {
        if self.seg.active(segment_id, SEG_LVL_SKIP) {
            return true;
        }
        let ctx = usize::from(b.above.is_some_and(|m| m.skip))
            + usize::from(b.left.is_some_and(|m| m.skip));
        let skip = d.read(Syntax::F.skip, self.probs.skip[ctx]);
        self.counts.skip[ctx][usize::from(skip)] += 1;
        skip
    }

    fn read_tx_size(&mut self, d: &mut BoolDecoder, b: &Block, allow_select: bool) -> u8 {
        let max_tx = tables::MAX_TX_SIZE[usize::from(b.size)];
        if allow_select && self.comp.tx_mode == TX_MODE_SELECT && b.size >= BLOCK_8X8 {
            let mut above = max_tx;
            let mut left = max_tx;
            if let Some(m) = b.above.filter(|m| !m.skip) {
                above = m.tx_size;
            }
            if let Some(m) = b.left.filter(|m| !m.skip) {
                left = m.tx_size;
            }
            if !b.avail_l {
                left = above;
            }
            if !b.avail_u {
                above = left;
            }
            let ctx = usize::from(above + left > max_tx);
            let p = self.probs.tx[usize::from(max_tx)][ctx];
            let mut tx = u8::from(d.read(Syntax::F.tx_size_bit, p[0]));
            if tx != 0 && max_tx >= 2 {
                tx += u8::from(d.read(Syntax::F.tx_size_bit, p[1]));
                if tx != 1 && max_tx >= 3 {
                    tx += u8::from(d.read(Syntax::F.tx_size_bit, p[2]));
                }
            }
            self.counts.tx[usize::from(max_tx)][ctx][usize::from(tx)] += 1;
            tx
        } else {
            max_tx.min(tables::TX_MODE_TO_BIGGEST_TX_SIZE[usize::from(self.comp.tx_mode)])
        }
    }

    fn read_segment_id(&mut self, d: &mut BoolDecoder) -> u8 {
        d.tree(
            Syntax::F.segment_id,
            &tables::SEGMENT_TREE,
            &self.seg.tree_probs,
        )
    }

    /// The mode info of a block in an intra frame (`intra_frame_mode_info`).
    pub fn intra_frame_mode_info(&mut self, d: &mut BoolDecoder, b: &Block) -> MiInfo {
        let mut mi = MiInfo {
            size: b.size,
            ..MiInfo::default()
        };
        mi.segment_id = if self.seg.enabled && self.seg.update_map {
            self.read_segment_id(d)
        } else {
            0
        };
        mi.skip = self.read_skip(d, b, mi.segment_id);
        mi.tx_size = self.read_tx_size(d, b, true);
        let above_modes = b.above.map(|m| m.sub_modes);
        let left_modes = b.left.map(|m| m.sub_modes);
        if b.size >= BLOCK_8X8 {
            let a = above_modes.map_or(DC_PRED, |m| m[2]);
            let l = left_modes.map_or(DC_PRED, |m| m[1]);
            let mode = d.tree(
                Syntax::F.y_mode,
                &tables::INTRA_MODE_TREE,
                &tables::KF_Y_MODE_PROBS[usize::from(a)][usize::from(l)],
            );
            mi.y_mode = mode;
            mi.sub_modes = [mode; 4];
        } else {
            let w = usize::from(tables::NUM_4X4_WIDE[usize::from(b.size)]);
            let h = usize::from(tables::NUM_4X4_HIGH[usize::from(b.size)]);
            let mut mode = DC_PRED;
            for idy in (0..2).step_by(h) {
                for idx in (0..2).step_by(w) {
                    let a = if idy > 0 {
                        mi.sub_modes[idx]
                    } else {
                        above_modes.map_or(DC_PRED, |m| m[2 + idx])
                    };
                    let l = if idx > 0 {
                        mi.sub_modes[idy * 2]
                    } else {
                        left_modes.map_or(DC_PRED, |m| m[1 + idy * 2])
                    };
                    mode = d.tree(
                        Syntax::F.sub_mode,
                        &tables::INTRA_MODE_TREE,
                        &tables::KF_Y_MODE_PROBS[usize::from(a)][usize::from(l)],
                    );
                    for y2 in 0..h {
                        for x2 in 0..w {
                            mi.sub_modes[(idy + y2) * 2 + idx + x2] = mode;
                        }
                    }
                }
            }
            mi.y_mode = mode;
        }
        mi.uv_mode = d.tree(
            Syntax::F.uv_mode,
            &tables::INTRA_MODE_TREE,
            &tables::KF_UV_MODE_PROBS[usize::from(mi.y_mode)],
        );
        mi
    }

    /// The segment of a block in an inter frame (`inter_segment_id`).
    fn inter_segment_id(&mut self, d: &mut BoolDecoder, b: &Block) -> u8 {
        if !self.seg.enabled {
            return 0;
        }
        let bw = usize::from(tables::NUM_8X8_WIDE[usize::from(b.size)]);
        let bh = usize::from(tables::NUM_8X8_HIGH[usize::from(b.size)]);
        let xmis = (self.mi_cols - b.mi_col).min(bw);
        let ymis = (self.mi_rows - b.mi_row).min(bh);
        let mut predicted = 7u8;
        for y in 0..ymis {
            for x in 0..xmis {
                let at = (b.mi_row + y) * self.mi_cols + b.mi_col + x;
                predicted = predicted.min(self.prev_segment_ids.get(at).copied().unwrap_or(0));
            }
        }
        if !self.seg.update_map {
            return predicted;
        }
        if !self.seg.temporal_update {
            return self.read_segment_id(d);
        }
        let ctx = usize::from(self.left_seg_pred[b.mi_row & 7] + self.above_seg_pred[b.mi_col]);
        let pred_flag = d.read(Syntax::F.seg_id_predicted, self.seg.pred_probs[ctx.min(2)]);
        let id = if pred_flag {
            predicted
        } else {
            self.read_segment_id(d)
        };
        for i in 0..bw {
            if let Some(p) = self.above_seg_pred.get_mut(b.mi_col + i) {
                *p = u8::from(pred_flag);
            }
        }
        for i in 0..bh {
            self.left_seg_pred[(b.mi_row + i) & 7] = u8::from(pred_flag);
        }
        id
    }

    /// The mode info of a block in an inter frame (`inter_frame_mode_info`).
    pub fn inter_frame_mode_info(
        &mut self,
        d: &mut BoolDecoder,
        b: &Block,
    ) -> Result<MiInfo, Vp9Error> {
        let n = Neighbours::of(b);
        let mut mi = MiInfo {
            size: b.size,
            ..MiInfo::default()
        };
        mi.segment_id = self.inter_segment_id(d, b);
        mi.skip = self.read_skip(d, b, mi.segment_id);
        let is_inter = if self.seg.active(mi.segment_id, SEG_LVL_REF_FRAME) {
            self.seg.data(mi.segment_id, SEG_LVL_REF_FRAME) != i16::from(INTRA_FRAME)
        } else {
            let ctx = if n.avail_u && n.avail_l {
                if n.left_intra() && n.above_intra() {
                    3
                } else {
                    usize::from(n.left_intra() || n.above_intra())
                }
            } else if n.avail_u || n.avail_l {
                2 * usize::from(if n.avail_u {
                    n.above_intra()
                } else {
                    n.left_intra()
                })
            } else {
                0
            };
            let v = d.read(Syntax::F.is_inter, self.probs.is_inter[ctx]);
            self.counts.is_inter[ctx][usize::from(v)] += 1;
            v
        };
        mi.tx_size = self.read_tx_size(d, b, !mi.skip || !is_inter);
        if is_inter {
            self.inter_block_mode_info(d, b, &n, &mut mi)?;
        } else {
            self.intra_block_mode_info(d, b, &mut mi);
        }
        Ok(mi)
    }

    fn intra_block_mode_info(&mut self, d: &mut BoolDecoder, b: &Block, mi: &mut MiInfo) {
        mi.ref_frame = [INTRA_FRAME, NONE];
        mi.interp_filter = 3;
        if b.size >= BLOCK_8X8 {
            let ctx = usize::from(tables::SIZE_GROUP[usize::from(b.size)]);
            let mode = d.tree(
                Syntax::F.y_mode,
                &tables::INTRA_MODE_TREE,
                &self.probs.y_mode[ctx],
            );
            self.counts.y_mode[ctx][usize::from(mode)] += 1;
            mi.y_mode = mode;
            mi.sub_modes = [mode; 4];
        } else {
            let w = usize::from(tables::NUM_4X4_WIDE[usize::from(b.size)]);
            let h = usize::from(tables::NUM_4X4_HIGH[usize::from(b.size)]);
            let mut mode = DC_PRED;
            for idy in (0..2).step_by(h) {
                for idx in (0..2).step_by(w) {
                    mode = d.tree(
                        Syntax::F.sub_mode,
                        &tables::INTRA_MODE_TREE,
                        &self.probs.y_mode[0],
                    );
                    self.counts.y_mode[0][usize::from(mode)] += 1;
                    for y2 in 0..h {
                        for x2 in 0..w {
                            mi.sub_modes[(idy + y2) * 2 + idx + x2] = mode;
                        }
                    }
                }
            }
            mi.y_mode = mode;
        }
        let y = usize::from(mi.y_mode);
        mi.uv_mode = d.tree(
            Syntax::F.uv_mode,
            &tables::INTRA_MODE_TREE,
            &self.probs.uv_mode[y],
        );
        self.counts.uv_mode[y][usize::from(mi.uv_mode)] += 1;
    }

    fn read_ref_frames(&mut self, d: &mut BoolDecoder, n: &Neighbours, segment_id: u8) -> [i8; 2] {
        if self.seg.active(segment_id, SEG_LVL_REF_FRAME) {
            return [
                self.seg.data(segment_id, SEG_LVL_REF_FRAME).clamp(0, 3) as i8,
                NONE,
            ];
        }
        let comp_mode = if self.comp.reference_mode == REFERENCE_MODE_SELECT {
            let ctx = self.comp_mode_ctx(n);
            let v = d.read(Syntax::F.comp_mode, self.probs.comp_mode[ctx]);
            self.counts.comp_mode[ctx][usize::from(v)] += 1;
            if v { COMPOUND_REFERENCE } else { 0 }
        } else {
            self.comp.reference_mode
        };
        if comp_mode == COMPOUND_REFERENCE {
            let fixed = self.comp.comp_fixed_ref;
            let idx = usize::from(self.hdr.sign_bias[fixed as usize & 3]);
            let ctx = self.comp_ref_ctx(n);
            let bit = d.read(Syntax::F.comp_ref, self.probs.comp_ref[ctx]);
            self.counts.comp_ref[ctx][usize::from(bit)] += 1;
            let mut r = [NONE; 2];
            r[idx] = fixed;
            r[1 - idx] = self.comp.comp_var_ref[usize::from(bit)];
            r
        } else {
            let ctx = single_ref_p1_ctx(n);
            let p1 = d.read(Syntax::F.single_ref_p1, self.probs.single_ref[ctx][0]);
            self.counts.single_ref[ctx][0][usize::from(p1)] += 1;
            let r = if p1 {
                let ctx = single_ref_p2_ctx(n);
                let p2 = d.read(Syntax::F.single_ref_p2, self.probs.single_ref[ctx][1]);
                self.counts.single_ref[ctx][1][usize::from(p2)] += 1;
                if p2 { ALTREF_FRAME } else { GOLDEN_FRAME }
            } else {
                LAST_FRAME
            };
            [r, NONE]
        }
    }

    fn comp_mode_ctx(&self, n: &Neighbours) -> usize {
        let fixed = self.comp.comp_fixed_ref;
        if n.avail_u && n.avail_l {
            if n.above_single() && n.left_single() {
                usize::from((n.above[0] == fixed) ^ (n.left[0] == fixed))
            } else if n.above_single() {
                2 + usize::from(n.above[0] == fixed || n.above_intra())
            } else if n.left_single() {
                2 + usize::from(n.left[0] == fixed || n.left_intra())
            } else {
                4
            }
        } else if n.avail_u {
            if n.above_single() {
                usize::from(n.above[0] == fixed)
            } else {
                3
            }
        } else if n.avail_l {
            if n.left_single() {
                usize::from(n.left[0] == fixed)
            } else {
                3
            }
        } else {
            1
        }
    }

    fn comp_ref_ctx(&self, n: &Neighbours) -> usize {
        let fix_ref_idx = usize::from(self.hdr.sign_bias[self.comp.comp_fixed_ref as usize & 3]);
        let var_ref_idx = 1 - fix_ref_idx;
        let var0 = self.comp.comp_var_ref[0];
        let var1 = self.comp.comp_var_ref[1];
        let fixed = self.comp.comp_fixed_ref;
        if n.avail_u && n.avail_l {
            if n.above_intra() && n.left_intra() {
                2
            } else if n.left_intra() {
                if n.above_single() {
                    1 + 2 * usize::from(n.above[0] != var1)
                } else {
                    1 + 2 * usize::from(n.above[var_ref_idx] != var1)
                }
            } else if n.above_intra() {
                if n.left_single() {
                    1 + 2 * usize::from(n.left[0] != var1)
                } else {
                    1 + 2 * usize::from(n.left[var_ref_idx] != var1)
                }
            } else {
                let vrfa = if n.above_single() {
                    n.above[0]
                } else {
                    n.above[var_ref_idx]
                };
                let vrfl = if n.left_single() {
                    n.left[0]
                } else {
                    n.left[var_ref_idx]
                };
                if vrfa == vrfl && var1 == vrfa {
                    0
                } else if n.left_single() && n.above_single() {
                    if (vrfa == fixed && vrfl == var0) || (vrfl == fixed && vrfa == var0) {
                        4
                    } else if vrfa == vrfl {
                        3
                    } else {
                        1
                    }
                } else if n.left_single() || n.above_single() {
                    let vrfc = if n.left_single() { vrfa } else { vrfl };
                    let rfs = if n.above_single() { vrfa } else { vrfl };
                    if vrfc == var1 && rfs != var1 {
                        1
                    } else if rfs == var1 && vrfc != var1 {
                        2
                    } else {
                        4
                    }
                } else if vrfa == vrfl {
                    4
                } else {
                    2
                }
            }
        } else if n.avail_u {
            if n.above_intra() {
                2
            } else if n.above_single() {
                3 * usize::from(n.above[0] != var1)
            } else {
                4 * usize::from(n.above[var_ref_idx] != var1)
            }
        } else if n.avail_l {
            if n.left_intra() {
                2
            } else if n.left_single() {
                3 * usize::from(n.left[0] != var1)
            } else {
                4 * usize::from(n.left[var_ref_idx] != var1)
            }
        } else {
            2
        }
    }

    fn inter_block_mode_info(
        &mut self,
        d: &mut BoolDecoder,
        b: &Block,
        n: &Neighbours,
        mi: &mut MiInfo,
    ) -> Result<(), Vp9Error> {
        mi.ref_frame = self.read_ref_frames(d, n, mi.segment_id);
        if mi.ref_frame[0] <= INTRA_FRAME {
            return Err(Vp9Error::Corrupt("an inter block has no reference frame"));
        }
        let is_compound = mi.ref_frame[1] > INTRA_FRAME;
        let refs = 1 + usize::from(is_compound);
        let mut nearest = [Mv::ZERO; 2];
        let mut near = [Mv::ZERO; 2];
        let mut best = [Mv::ZERO; 2];
        for j in 0..refs {
            let list = self.find_mv_refs(b, mi.ref_frame[j], -1, mi);
            let found = self.find_best_ref_mvs(b, list);
            nearest[j] = found[0];
            near[j] = found[1];
            best[j] = found[0];
        }
        let mode_ctx = self.mode_context(b);
        if self.seg.active(mi.segment_id, SEG_LVL_SKIP) {
            mi.y_mode = ZEROMV;
            if b.size < BLOCK_8X8 {
                return Err(Vp9Error::Corrupt("a segment skips blocks smaller than 8x8"));
            }
        } else if b.size >= BLOCK_8X8 {
            mi.y_mode = self.read_inter_mode(d, mode_ctx);
        }
        mi.interp_filter = if self.hdr.interp_filter == SWITCHABLE {
            let left = if n.avail_l && n.left[0] > INTRA_FRAME {
                b.left.map_or(3, |m| m.interp_filter)
            } else {
                3
            };
            let above = if n.avail_u && n.above[0] > INTRA_FRAME {
                b.above.map_or(3, |m| m.interp_filter)
            } else {
                3
            };
            let ctx = if left == above {
                left
            } else if left == 3 && above != 3 {
                above
            } else if left != 3 && above == 3 {
                left
            } else {
                3
            };
            let ctx = usize::from(ctx);
            let f = d.tree(
                Syntax::F.interp_filter,
                &tables::INTERP_FILTER_TREE,
                &self.probs.interp_filter[ctx],
            );
            self.counts.interp_filter[ctx][usize::from(f)] += 1;
            f
        } else {
            self.hdr.interp_filter
        };
        if b.size < BLOCK_8X8 {
            let w = usize::from(tables::NUM_4X4_WIDE[usize::from(b.size)]);
            let h = usize::from(tables::NUM_4X4_HIGH[usize::from(b.size)]);
            for idy in (0..2).step_by(h) {
                for idx in (0..2).step_by(w) {
                    let block = idy * 2 + idx;
                    mi.y_mode = self.read_inter_mode(d, mode_ctx);
                    if mi.y_mode == NEARESTMV || mi.y_mode == NEARMV {
                        for j in 0..refs {
                            let (a, bb) = self.append_sub8x8_mvs(b, block, j, mi);
                            nearest[j] = a;
                            near[j] = bb;
                        }
                    }
                    let mv = self.assign_mv(d, mi.y_mode, refs, &nearest, &near, &best);
                    for y2 in 0..h {
                        for x2 in 0..w {
                            let k = (idy + y2) * 2 + idx + x2;
                            mi.sub_modes[k] = mi.y_mode;
                            for (j, &m) in mv.iter().enumerate().take(refs) {
                                mi.mv[j][k] = m;
                            }
                        }
                    }
                }
            }
        } else {
            let mv = self.assign_mv(d, mi.y_mode, refs, &nearest, &near, &best);
            for (j, &m) in mv.iter().enumerate().take(refs) {
                mi.mv[j] = [m; 4];
            }
        }
        Ok(())
    }

    fn read_inter_mode(&mut self, d: &mut BoolDecoder, ctx: usize) -> u8 {
        let v = d.tree(
            Syntax::F.inter_mode,
            &tables::INTER_MODE_TREE,
            &self.probs.inter_mode[ctx],
        );
        self.counts.inter_mode[ctx][usize::from(v)] += 1;
        NEARESTMV + v
    }

    fn assign_mv(
        &mut self,
        d: &mut BoolDecoder,
        mode: u8,
        refs: usize,
        nearest: &[Mv; 2],
        near: &[Mv; 2],
        best: &[Mv; 2],
    ) -> [Mv; 2] {
        let mut mv = [Mv::ZERO; 2];
        for i in 0..refs {
            mv[i] = match mode {
                NEWMV => self.read_mv(d, best[i]),
                NEARESTMV => nearest[i],
                NEARMV => near[i],
                _ => Mv::ZERO,
            };
        }
        mv
    }
}

fn single_ref_p1_ctx(n: &Neighbours) -> usize {
    let last = |r: i8| r == LAST_FRAME;
    if n.avail_u && n.avail_l {
        if n.above_intra() && n.left_intra() {
            2
        } else if n.left_intra() {
            if n.above_single() {
                4 * usize::from(last(n.above[0]))
            } else {
                1 + usize::from(last(n.above[0]) || last(n.above[1]))
            }
        } else if n.above_intra() {
            if n.left_single() {
                4 * usize::from(last(n.left[0]))
            } else {
                1 + usize::from(last(n.left[0]) || last(n.left[1]))
            }
        } else if n.above_single() && n.left_single() {
            2 * usize::from(last(n.above[0])) + 2 * usize::from(last(n.left[0]))
        } else if !n.above_single() && !n.left_single() {
            1 + usize::from(
                last(n.above[0]) || last(n.above[1]) || last(n.left[0]) || last(n.left[1]),
            )
        } else {
            let rfs = if n.above_single() {
                n.above[0]
            } else {
                n.left[0]
            };
            let crf1 = if n.above_single() {
                n.left[0]
            } else {
                n.above[0]
            };
            let crf2 = if n.above_single() {
                n.left[1]
            } else {
                n.above[1]
            };
            if last(rfs) {
                3 + usize::from(last(crf1) || last(crf2))
            } else {
                usize::from(last(crf1) || last(crf2))
            }
        }
    } else if n.avail_u {
        if n.above_intra() {
            2
        } else if n.above_single() {
            4 * usize::from(last(n.above[0]))
        } else {
            1 + usize::from(last(n.above[0]) || last(n.above[1]))
        }
    } else if n.avail_l {
        if n.left_intra() {
            2
        } else if n.left_single() {
            4 * usize::from(last(n.left[0]))
        } else {
            1 + usize::from(last(n.left[0]) || last(n.left[1]))
        }
    } else {
        2
    }
}

fn single_ref_p2_ctx(n: &Neighbours) -> usize {
    let golden = |r: i8| r == GOLDEN_FRAME;
    let last = |r: i8| r == LAST_FRAME;
    if n.avail_u && n.avail_l {
        if n.above_intra() && n.left_intra() {
            2
        } else if n.left_intra() {
            if n.above_single() {
                if last(n.above[0]) {
                    3
                } else {
                    4 * usize::from(golden(n.above[0]))
                }
            } else {
                1 + 2 * usize::from(golden(n.above[0]) || golden(n.above[1]))
            }
        } else if n.above_intra() {
            if n.left_single() {
                if last(n.left[0]) {
                    3
                } else {
                    4 * usize::from(golden(n.left[0]))
                }
            } else {
                1 + 2 * usize::from(golden(n.left[0]) || golden(n.left[1]))
            }
        } else if n.above_single() && n.left_single() {
            if last(n.above[0]) && last(n.left[0]) {
                3
            } else if last(n.above[0]) {
                4 * usize::from(golden(n.left[0]))
            } else if last(n.left[0]) {
                4 * usize::from(golden(n.above[0]))
            } else {
                2 * usize::from(golden(n.above[0])) + 2 * usize::from(golden(n.left[0]))
            }
        } else if !n.above_single() && !n.left_single() {
            if n.above[0] == n.left[0] && n.above[1] == n.left[1] {
                3 * usize::from(golden(n.above[0]) || golden(n.above[1]))
            } else {
                2
            }
        } else {
            let rfs = if n.above_single() {
                n.above[0]
            } else {
                n.left[0]
            };
            let crf1 = if n.above_single() {
                n.left[0]
            } else {
                n.above[0]
            };
            let crf2 = if n.above_single() {
                n.left[1]
            } else {
                n.above[1]
            };
            if golden(rfs) {
                3 + usize::from(golden(crf1) || golden(crf2))
            } else if rfs == ALTREF_FRAME {
                usize::from(golden(crf1) || golden(crf2))
            } else {
                1 + 2 * usize::from(golden(crf1) || golden(crf2))
            }
        }
    } else if n.avail_u {
        if n.above_intra() || (last(n.above[0]) && n.above_single()) {
            2
        } else if n.above_single() {
            4 * usize::from(golden(n.above[0]))
        } else {
            3 * usize::from(golden(n.above[0]) || golden(n.above[1]))
        }
    } else if n.avail_l {
        if n.left_intra() || (last(n.left[0]) && n.left_single()) {
            2
        } else if n.left_single() {
            4 * usize::from(golden(n.left[0]))
        } else {
            3 * usize::from(golden(n.left[0]) || golden(n.left[1]))
        }
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn neighbours(above: Option<[i8; 2]>, left: Option<[i8; 2]>) -> Neighbours {
        Neighbours {
            avail_u: above.is_some(),
            avail_l: left.is_some(),
            above: above.unwrap_or([INTRA_FRAME, NONE]),
            left: left.unwrap_or([INTRA_FRAME, NONE]),
        }
    }

    #[test]
    fn single_reference_contexts() {
        // No neighbours: 2. Both last: 4 for the first bit. An intra neighbour and a golden one: 0 then 4.
        assert_eq!(single_ref_p1_ctx(&neighbours(None, None)), 2);
        let both_last = neighbours(Some([LAST_FRAME, NONE]), Some([LAST_FRAME, NONE]));
        assert_eq!(single_ref_p1_ctx(&both_last), 4);
        assert_eq!(single_ref_p2_ctx(&both_last), 3);
        let golden = neighbours(Some([GOLDEN_FRAME, NONE]), Some([INTRA_FRAME, NONE]));
        assert_eq!(single_ref_p1_ctx(&golden), 0);
        assert_eq!(single_ref_p2_ctx(&golden), 4);
        // A compound neighbour above only
        let compound = neighbours(Some([LAST_FRAME, ALTREF_FRAME]), None);
        assert_eq!(single_ref_p1_ctx(&compound), 2);
        assert_eq!(single_ref_p2_ctx(&compound), 0);
    }

    #[test]
    fn neighbours_of_a_block_at_the_corner_are_intra() {
        let b = Block {
            mi_row: 0,
            mi_col: 0,
            size: BLOCK_8X8,
            avail_u: false,
            avail_l: false,
            above: None,
            left: None,
        };
        let n = Neighbours::of(&b);
        assert!(n.above_intra() && n.left_intra() && n.above_single() && n.left_single());
    }
}
