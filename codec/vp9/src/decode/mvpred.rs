//! Motion vector prediction (specification section 6.5): the candidate motion vectors a block's neighbours (and the
//! previous frame) give, the inter mode context, and reading a motion vector's difference from the best candidate.

use super::syntax::Syntax;
use crate::decode::block::{INTRA_FRAME, MiInfo, Mv};
use crate::decode::bool_decoder::BoolDecoder;
use crate::decode::tables;
use crate::decode::tiles::{Block, FrameCtx};

const MV_BORDER: i32 = 128;
const BORDERINPIXELS: i32 = 160;
const INTERP_EXTEND: i32 = 4;
const COMPANDED_MVREF_THRESH: i32 = 8;

/// The candidate list being built (`RefListMv`, `RefMvCount`).
struct Candidates {
    list: [Mv; 2],
    count: usize,
}

impl Candidates {
    fn add(&mut self, mv: Mv) {
        if self.count >= 2 || (self.count > 0 && mv == self.list[0]) {
            return;
        }
        self.list[self.count] = mv;
        self.count += 1;
    }
}

/// Whether a motion vector is small enough for eighth-sample precision (`use_mv_hp`).
fn use_mv_hp(mv: Mv) -> bool {
    (mv.row.abs() >> 3) < COMPANDED_MVREF_THRESH && (mv.col.abs() >> 3) < COMPANDED_MVREF_THRESH
}

impl FrameCtx<'_> {
    fn inside(&self, row: isize, col: isize) -> bool {
        row >= 0
            && (row as usize) < self.mi_rows
            && col >= self.mi_col_start as isize
            && (col as usize) < self.mi_col_end
    }

    fn candidate(&self, b: &Block, i: usize) -> Option<(usize, i8)> {
        let search = tables::MV_REF_BLOCKS[usize::from(b.size)][i];
        let row = b.mi_row as isize + isize::from(search[0]);
        let col = b.mi_col as isize + isize::from(search[1]);
        self.inside(row, col)
            .then(|| (row as usize * self.mi_cols + col as usize, search[1]))
    }

    /// The inter mode context: how the two nearest neighbours were predicted.
    pub fn mode_context(&self, b: &Block) -> usize {
        let mut counter = 0usize;
        for i in 0..2 {
            if let Some((at, _)) = self.candidate(b, i) {
                counter +=
                    usize::from(tables::MODE_2_COUNTER[usize::from(self.mi[at].y_mode).min(13)]);
            }
        }
        usize::from(tables::COUNTER_TO_CONTEXT[counter.min(18)]).min(6)
    }

    fn clamp_row(&self, b: &Block, v: i32, border: i32) -> i32 {
        let bh = i32::from(tables::NUM_8X8_HIGH[usize::from(b.size)]);
        let to_top = -((b.mi_row as i32 * 8) * 8);
        let to_bottom = ((self.mi_rows as i32 - bh - b.mi_row as i32) * 8) * 8;
        v.clamp(to_top - border, to_bottom + border)
    }

    fn clamp_col(&self, b: &Block, v: i32, border: i32) -> i32 {
        let bw = i32::from(tables::NUM_8X8_WIDE[usize::from(b.size)]);
        let to_left = -((b.mi_col as i32 * 8) * 8);
        let to_right = ((self.mi_cols as i32 - bw - b.mi_col as i32) * 8) * 8;
        v.clamp(to_left - border, to_right + border)
    }

    /// The two candidate motion vectors for `ref_frame` (`find_mv_refs`); `block` is the 4x4 quarter of an 8x8
    /// block being predicted, or -1 for the whole block.
    pub fn find_mv_refs(&self, b: &Block, ref_frame: i8, block: i32, _mi: &MiInfo) -> [Mv; 2] {
        let mut c = Candidates {
            list: [Mv::ZERO; 2],
            count: 0,
        };
        let mut different_ref_found = false;
        let sign_bias = &self.hdr.sign_bias;
        for i in 0..2 {
            if let Some((at, delta_col)) = self.candidate(b, i) {
                different_ref_found = true;
                let m = &self.mi[at];
                for j in 0..2 {
                    if m.ref_frame[j] == ref_frame {
                        let idx = if block >= 0 {
                            usize::from(
                                tables::IDX_N_COLUMN_TO_SUBBLOCK[block as usize & 3]
                                    [usize::from(delta_col == 0)],
                            )
                        } else {
                            3
                        };
                        c.add(m.mv[j][idx]);
                        break;
                    }
                }
            }
        }
        for i in 2..8 {
            if let Some((at, _)) = self.candidate(b, i) {
                different_ref_found = true;
                let m = &self.mi[at];
                if let Some(j) = (0..2).find(|&j| m.ref_frame[j] == ref_frame) {
                    c.add(m.mv[j][3]);
                }
            }
        }
        let prev = self
            .prev_mvs
            .and_then(|p| p.get(b.mi_row * self.mi_cols + b.mi_col));
        if let Some(p) = prev
            && let Some(j) = (0..2).find(|&j| p.ref_frame[j] == ref_frame)
        {
            c.add(p.mv[j]);
        }
        let scale = |frame: i8, mv: Mv| -> Mv {
            if sign_bias[frame as usize & 3] != sign_bias[ref_frame as usize & 3] {
                Mv {
                    row: -mv.row,
                    col: -mv.col,
                }
            } else {
                mv
            }
        };
        let diff = |c: &mut Candidates, frames: [i8; 2], mvs: [Mv; 2]| {
            let same = mvs[0] == mvs[1];
            if frames[0] > INTRA_FRAME && frames[0] != ref_frame {
                c.add(scale(frames[0], mvs[0]));
            }
            if frames[1] > INTRA_FRAME && frames[1] != ref_frame && !same {
                c.add(scale(frames[1], mvs[1]));
            }
        };
        if different_ref_found {
            for i in 0..8 {
                if let Some((at, _)) = self.candidate(b, i) {
                    let m = &self.mi[at];
                    diff(&mut c, m.ref_frame, [m.mv[0][3], m.mv[1][3]]);
                }
            }
        }
        if let Some(p) = prev {
            diff(&mut c, p.ref_frame, p.mv);
        }
        for mv in &mut c.list {
            mv.row = self.clamp_row(b, mv.row, MV_BORDER);
            mv.col = self.clamp_col(b, mv.col, MV_BORDER);
        }
        c.list
    }

    /// The candidates with their precision lowered when eighths aren't used, and clamped (`find_best_ref_mvs`).
    pub fn find_best_ref_mvs(&self, b: &Block, mut list: [Mv; 2]) -> [Mv; 2] {
        let border = (BORDERINPIXELS - INTERP_EXTEND) << 3;
        for mv in &mut list {
            let (mut row, mut col) = (mv.row, mv.col);
            if !self.hdr.allow_high_precision_mv || !use_mv_hp(*mv) {
                if row & 1 != 0 {
                    row += if row > 0 { -1 } else { 1 };
                }
                if col & 1 != 0 {
                    col += if col > 0 { -1 } else { 1 };
                }
            }
            mv.row = self.clamp_row(b, row, border);
            mv.col = self.clamp_col(b, col, border);
        }
        list
    }

    /// The nearest and near motion vectors for a 4x4 quarter of a block (`append_sub8x8_mvs`).
    pub fn append_sub8x8_mvs(
        &self,
        b: &Block,
        block: usize,
        ref_list: usize,
        mi: &MiInfo,
    ) -> (Mv, Mv) {
        let list = self.find_mv_refs(b, mi.ref_frame[ref_list], block as i32, mi);
        let block_mvs = &mi.mv[ref_list];
        let mut out = [Mv::ZERO; 2];
        let mut dst = 1;
        if block == 0 {
            out = list;
            dst = 2;
        } else if block <= 2 {
            out[0] = block_mvs[0];
        } else {
            out[0] = block_mvs[2];
            for idx in [1, 0] {
                if dst < 2 && block_mvs[idx] != out[0] {
                    out[dst] = block_mvs[idx];
                    dst += 1;
                }
            }
        }
        for mv in list {
            if dst < 2 && mv != out[0] {
                out[dst] = mv;
                dst += 1;
            }
        }
        if dst < 2 {
            out[dst] = Mv::ZERO;
        }
        (out[0], out[1])
    }

    /// Reads a motion vector as a difference from `best` (`read_mv`).
    pub fn read_mv(&mut self, d: &mut BoolDecoder, best: Mv) -> Mv {
        let use_hp = self.hdr.allow_high_precision_mv && use_mv_hp(best);
        let scope = d.enter(Syntax::F.mv, None);
        let joint = d.tree(
            Syntax::F.mv_joint,
            &tables::MV_JOINT_TREE,
            &self.probs.mv_joint,
        );
        self.counts.mv_joint[usize::from(joint)] += 1;
        let mut diff = Mv::ZERO;
        if joint == 2 || joint == 3 {
            diff.row = self.read_mv_component(d, 0, use_hp);
        }
        if joint == 1 || joint == 3 {
            diff.col = self.read_mv_component(d, 1, use_hp);
        }
        d.exit(scope);
        Mv {
            row: best.row + diff.row,
            col: best.col + diff.col,
        }
    }

    fn read_mv_component(&mut self, d: &mut BoolDecoder, comp: usize, use_hp: bool) -> i32 {
        let p = self.probs;
        let counts = &mut *self.counts;
        let scope = d.enter(Syntax::F.mv_component, Some(comp as u32));
        let sign = d.read(Syntax::F.mv_sign, p.mv_sign[comp]);
        counts.mv_sign[comp][usize::from(sign)] += 1;
        let class = usize::from(d.tree(
            Syntax::F.mv_class,
            &tables::MV_CLASS_TREE,
            &p.mv_class[comp],
        ));
        counts.mv_class[comp][class] += 1;
        let mag = if class == 0 {
            let bit = usize::from(d.read(Syntax::F.mv_class0_bit, p.mv_class0_bit[comp]));
            counts.mv_class0_bit[comp][bit] += 1;
            let fr = usize::from(d.tree(
                Syntax::F.mv_class0_fr,
                &tables::MV_FR_TREE,
                &p.mv_class0_fr[comp][bit],
            ));
            counts.mv_class0_fr[comp][bit][fr] += 1;
            let hp = if use_hp {
                usize::from(d.read(Syntax::F.mv_class0_hp, p.mv_class0_hp[comp]))
            } else {
                1
            };
            counts.mv_class0_hp[comp][hp] += 1;
            ((bit << 3) | (fr << 1) | hp) as i32 + 1
        } else {
            let mut v = 0usize;
            for i in 0..class {
                let bit = usize::from(d.read(Syntax::F.mv_bit, p.mv_bits[comp][i]));
                counts.mv_bits[comp][i][bit] += 1;
                v |= bit << i;
            }
            let fr = usize::from(d.tree(Syntax::F.mv_fr, &tables::MV_FR_TREE, &p.mv_fr[comp]));
            counts.mv_fr[comp][fr] += 1;
            let hp = if use_hp {
                usize::from(d.read(Syntax::F.mv_hp, p.mv_hp[comp]))
            } else {
                1
            };
            counts.mv_hp[comp][hp] += 1;
            (2i32 << (class + 2)) + ((v << 3) | (fr << 1) | hp) as i32 + 1
        };
        d.exit(scope);
        if sign { -mag } else { mag }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_vectors_keep_their_eighths() {
        assert!(use_mv_hp(Mv { row: 63, col: -63 }));
        assert!(!use_mv_hp(Mv { row: 64, col: 0 }));
        assert!(!use_mv_hp(Mv { row: 0, col: -64 }));
    }

    #[test]
    fn candidates_are_kept_once_and_at_most_two() {
        let mut c = Candidates {
            list: [Mv::ZERO; 2],
            count: 0,
        };
        let a = Mv { row: 4, col: 8 };
        c.add(a);
        c.add(a);
        assert_eq!(c.count, 1);
        c.add(Mv { row: -2, col: 0 });
        c.add(Mv { row: 6, col: 6 });
        assert_eq!(c.list, [a, Mv { row: -2, col: 0 }]);
    }
}
