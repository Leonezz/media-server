//! Motion vector prediction (section 7.10): the stack of candidate motion vectors from neighbouring blocks and
//! the projected motion field, the contexts that come with it, and the samples local warp is fitted to.

use crate::decode::consts::*;
use crate::decode::frame::{INVALID_MV, Mv};
use crate::decode::tables::*;
use crate::decode::tile::TileDecoder;

fn has_newmv(mode: u8) -> bool {
    matches!(
        mode,
        NEWMV | NEW_NEWMV | NEAR_NEWMV | NEW_NEARMV | NEAREST_NEWMV | NEW_NEARESTMV
    )
}

impl TileDecoder<'_> {
    /// `lower_mv_precision`.
    pub fn lower_mv_precision(&self, mv: &mut Mv) {
        if self.hdr.allow_high_precision_mv {
            return;
        }
        for v in mv.iter_mut() {
            if self.hdr.force_integer_mv {
                let a = v.abs();
                let a_int = (a + 3) >> 3;
                *v = if *v > 0 { a_int << 3 } else { -(a_int << 3) };
            } else if *v & 1 != 0 {
                *v += if *v > 0 { -1 } else { 1 };
            }
        }
    }

    /// The setup global mv process: the motion of the block's centre under its reference's global motion.
    fn setup_global_mv(&self, ref_list: usize) -> Mv {
        let rf = self.b.ref_frame[ref_list];
        let mut mv = [0, 0];
        if rf > INTRA_FRAME {
            let typ = self.hdr.gm_type[rf as usize];
            let gm = &self.hdr.gm_params[rf as usize];
            if typ == TRANSLATION {
                mv = [
                    gm[0] >> (WARPEDMODEL_PREC_BITS - 3),
                    gm[1] >> (WARPEDMODEL_PREC_BITS - 3),
                ];
            } else if typ != IDENTITY {
                let x = (self.b.mi_col * 4 + block_width(self.b.mi_size) / 2) as i64 - 1;
                let y = (self.b.mi_row * 4 + block_height(self.b.mi_size) / 2) as i64 - 1;
                let xc = (i64::from(gm[2]) - (1 << WARPEDMODEL_PREC_BITS)) * x
                    + i64::from(gm[3]) * y
                    + i64::from(gm[0]);
                let yc = i64::from(gm[4]) * x
                    + (i64::from(gm[5]) - (1 << WARPEDMODEL_PREC_BITS)) * y
                    + i64::from(gm[1]);
                if self.hdr.allow_high_precision_mv {
                    mv = [
                        round2_signed_64(yc, 13) as i32,
                        round2_signed_64(xc, 13) as i32,
                    ];
                } else {
                    mv = [
                        round2_signed_64(yc, 14) as i32 * 2,
                        round2_signed_64(xc, 14) as i32 * 2,
                    ];
                }
            }
        }
        self.lower_mv_precision(&mut mv);
        mv
    }

    /// `find_mv_stack`.
    pub fn find_mv_stack(&mut self, is_compound: bool) {
        let bw4 = self.b.bw4;
        let bh4 = self.b.bh4;
        self.b.num_mv_found = 0;
        self.b.new_mv_count = 0;
        self.b.global_mvs[0] = self.setup_global_mv(0);
        if is_compound {
            self.b.global_mvs[1] = self.setup_global_mv(1);
        }
        self.b.found_match = false;
        self.scan_row(-1, is_compound);
        let mut found_above = self.b.found_match;
        self.b.found_match = false;
        self.scan_col(-1, is_compound);
        let mut found_left = self.b.found_match;
        self.b.found_match = false;
        if bw4.max(bh4) <= 16 {
            self.scan_point(-1, bw4 as isize, is_compound);
        }
        if self.b.found_match {
            found_above = true;
        }
        self.b.close_matches = usize::from(found_above) + usize::from(found_left);
        let num_nearest = self.b.num_mv_found;
        let num_new = self.b.new_mv_count;
        for i in 0..num_nearest {
            self.b.weight_stack[i] += REF_CAT_LEVEL;
        }
        self.b.zero_mv_context = 0;
        if self.hdr.use_ref_frame_mvs {
            self.temporal_scan(is_compound);
        }
        self.b.found_match = false;
        self.scan_point(-1, -1, is_compound);
        if self.b.found_match {
            found_above = true;
        }
        self.b.found_match = false;
        self.scan_row(-3, is_compound);
        if self.b.found_match {
            found_above = true;
        }
        self.b.found_match = false;
        self.scan_col(-3, is_compound);
        if self.b.found_match {
            found_left = true;
        }
        self.b.found_match = false;
        if bh4 > 1 {
            self.scan_row(-5, is_compound);
        }
        if self.b.found_match {
            found_above = true;
        }
        self.b.found_match = false;
        if bw4 > 1 {
            self.scan_col(-5, is_compound);
        }
        if self.b.found_match {
            found_left = true;
        }
        self.b.total_matches = usize::from(found_above) + usize::from(found_left);
        self.sort_stack(0, num_nearest, is_compound);
        self.sort_stack(num_nearest, self.b.num_mv_found, is_compound);
        if self.b.num_mv_found < 2 {
            self.extra_search(is_compound);
        }
        self.context_and_clamping(is_compound, num_new);
    }

    fn scan_row(&mut self, delta_row: isize, is_compound: bool) {
        let bw4 = self.b.bw4;
        let end4 = bw4.min(self.f.mi_cols - self.b.mi_col).min(16);
        let mut delta_col = 0isize;
        let use_step16 = bw4 >= 16;
        let mut delta_row = delta_row;
        if delta_row.abs() > 1 {
            delta_row += (self.b.mi_row & 1) as isize;
            delta_col = 1 - (self.b.mi_col & 1) as isize;
        }
        let mut i = 0;
        while i < end4 {
            let mv_row = self.b.mi_row as isize + delta_row;
            let mv_col = self.b.mi_col as isize + delta_col + i as isize;
            if !self.is_inside(mv_row, mv_col) {
                break;
            }
            let mut len = bw4.min(bw4_of(self.f.mi(mv_row as usize, mv_col as usize).mi_size));
            if delta_row.abs() > 1 {
                len = len.max(2);
            }
            if use_step16 {
                len = len.max(4);
            }
            let weight = len as u32 * 2;
            self.add_ref_mv_candidate(mv_row as usize, mv_col as usize, is_compound, weight);
            i += len;
        }
    }

    fn scan_col(&mut self, delta_col: isize, is_compound: bool) {
        let bh4 = self.b.bh4;
        let end4 = bh4.min(self.f.mi_rows - self.b.mi_row).min(16);
        let mut delta_row = 0isize;
        let use_step16 = bh4 >= 16;
        let mut delta_col = delta_col;
        if delta_col.abs() > 1 {
            delta_row = 1 - (self.b.mi_row & 1) as isize;
            delta_col += (self.b.mi_col & 1) as isize;
        }
        let mut i = 0;
        while i < end4 {
            let mv_row = self.b.mi_row as isize + delta_row + i as isize;
            let mv_col = self.b.mi_col as isize + delta_col;
            if !self.is_inside(mv_row, mv_col) {
                break;
            }
            let mut len = bh4.min(bh4_of(self.f.mi(mv_row as usize, mv_col as usize).mi_size));
            if delta_col.abs() > 1 {
                len = len.max(2);
            }
            if use_step16 {
                len = len.max(4);
            }
            let weight = len as u32 * 2;
            self.add_ref_mv_candidate(mv_row as usize, mv_col as usize, is_compound, weight);
            i += len;
        }
    }

    fn scan_point(&mut self, delta_row: isize, delta_col: isize, is_compound: bool) {
        let mv_row = self.b.mi_row as isize + delta_row;
        let mv_col = self.b.mi_col as isize + delta_col;
        if self.is_inside(mv_row, mv_col) && self.f.mi(mv_row as usize, mv_col as usize).written {
            self.add_ref_mv_candidate(mv_row as usize, mv_col as usize, is_compound, 4);
        }
    }

    fn temporal_scan(&mut self, is_compound: bool) {
        let bw4 = self.b.bw4 as isize;
        let bh4 = self.b.bh4 as isize;
        let step_w4 = if bw4 >= 16 { 4 } else { 2 };
        let step_h4 = if bh4 >= 16 { 4 } else { 2 };
        let mut delta_row = 0;
        while delta_row < bh4.min(16) {
            let mut delta_col = 0;
            while delta_col < bw4.min(16) {
                self.add_tpl_ref_mv(delta_row, delta_col, is_compound);
                delta_col += step_w4;
            }
            delta_row += step_h4;
        }
        let allow_extension = (2..16).contains(&bh4) && (2..16).contains(&bw4);
        if allow_extension {
            for (dr, dc) in [(bh4, -2), (bh4, bw4), (bh4 - 2, bw4)] {
                let row = (self.b.mi_row & 15) as isize + dr;
                let col = (self.b.mi_col & 15) as isize + dc;
                if (0..16).contains(&row) && (0..16).contains(&col) {
                    self.add_tpl_ref_mv(dr, dc, is_compound);
                }
            }
        }
    }

    fn add_tpl_ref_mv(&mut self, delta_row: isize, delta_col: isize, is_compound: bool) {
        let mv_row = (self.b.mi_row as isize + delta_row) | 1;
        let mv_col = (self.b.mi_col as isize + delta_col) | 1;
        if !self.is_inside(mv_row, mv_col) {
            return;
        }
        let x8 = (mv_col >> 1) as usize;
        let y8 = (mv_row >> 1) as usize;
        if delta_row == 0 && delta_col == 0 {
            self.b.zero_mv_context = 1;
        }
        let w8 = self.f.mi_cols >> 1;
        let field = |rf: i8| -> Mv {
            self.f
                .motion_field
                .get(rf as usize)
                .and_then(|m| m.get(y8 * w8 + x8))
                .copied()
                .unwrap_or([INVALID_MV; 2])
        };
        if !is_compound {
            let mut cand = field(self.b.ref_frame[0]);
            if cand[0] == INVALID_MV {
                return;
            }
            self.lower_mv_precision(&mut cand);
            if delta_row == 0 && delta_col == 0 {
                let g = self.b.global_mvs[0];
                self.b.zero_mv_context =
                    usize::from((cand[0] - g[0]).abs() >= 16 || (cand[1] - g[1]).abs() >= 16);
            }
            let n = self.b.num_mv_found;
            if let Some(idx) = (0..n).find(|&i| self.b.ref_stack_mv[i][0] == cand) {
                self.b.weight_stack[idx] += 2;
            } else if n < MAX_REF_MV_STACK_SIZE {
                self.b.ref_stack_mv[n][0] = cand;
                self.b.weight_stack[n] = 2;
                self.b.num_mv_found += 1;
            }
        } else {
            let mut c0 = field(self.b.ref_frame[0]);
            if c0[0] == INVALID_MV {
                return;
            }
            let mut c1 = field(self.b.ref_frame[1]);
            if c1[0] == INVALID_MV {
                return;
            }
            self.lower_mv_precision(&mut c0);
            self.lower_mv_precision(&mut c1);
            if delta_row == 0 && delta_col == 0 {
                let g = self.b.global_mvs;
                self.b.zero_mv_context = usize::from(
                    (c0[0] - g[0][0]).abs() >= 16
                        || (c0[1] - g[0][1]).abs() >= 16
                        || (c1[0] - g[1][0]).abs() >= 16
                        || (c1[1] - g[1][1]).abs() >= 16,
                );
            }
            let n = self.b.num_mv_found;
            if let Some(idx) =
                (0..n).find(|&i| self.b.ref_stack_mv[i][0] == c0 && self.b.ref_stack_mv[i][1] == c1)
            {
                self.b.weight_stack[idx] += 2;
            } else if n < MAX_REF_MV_STACK_SIZE {
                self.b.ref_stack_mv[n] = [c0, c1];
                self.b.weight_stack[n] = 2;
                self.b.num_mv_found += 1;
            }
        }
    }

    fn add_ref_mv_candidate(
        &mut self,
        mv_row: usize,
        mv_col: usize,
        is_compound: bool,
        weight: u32,
    ) {
        let m = *self.f.mi(mv_row, mv_col);
        if !m.is_inter {
            return;
        }
        if !is_compound {
            for cand_list in 0..2 {
                if m.ref_frame[cand_list] == self.b.ref_frame[0] {
                    // search stack
                    let large = block_width(m.mi_size).min(block_height(m.mi_size)) >= 8;
                    let mut cand = if (m.y_mode == GLOBALMV || m.y_mode == GLOBAL_GLOBALMV)
                        && self.hdr.gm_type[self.b.ref_frame[0].max(0) as usize] > TRANSLATION
                        && large
                    {
                        self.b.global_mvs[0]
                    } else {
                        m.mv[cand_list]
                    };
                    self.lower_mv_precision(&mut cand);
                    if has_newmv(m.y_mode) {
                        self.b.new_mv_count += 1;
                    }
                    self.b.found_match = true;
                    let n = self.b.num_mv_found;
                    if let Some(idx) = (0..n).find(|&i| self.b.ref_stack_mv[i][0] == cand) {
                        self.b.weight_stack[idx] += weight;
                    } else if n < MAX_REF_MV_STACK_SIZE {
                        self.b.ref_stack_mv[n][0] = cand;
                        self.b.weight_stack[n] = weight;
                        self.b.num_mv_found += 1;
                    }
                }
            }
        } else if m.ref_frame[0] == self.b.ref_frame[0] && m.ref_frame[1] == self.b.ref_frame[1] {
            // compound search stack
            let mut cands = m.mv;
            if m.y_mode == GLOBAL_GLOBALMV {
                for (r, c) in cands.iter_mut().enumerate() {
                    if self.hdr.gm_type[self.b.ref_frame[r].max(0) as usize] > TRANSLATION {
                        *c = self.b.global_mvs[r];
                    }
                }
            }
            for c in cands.iter_mut() {
                self.lower_mv_precision(c);
            }
            self.b.found_match = true;
            let n = self.b.num_mv_found;
            if let Some(idx) = (0..n).find(|&i| self.b.ref_stack_mv[i] == cands) {
                self.b.weight_stack[idx] += weight;
            } else if n < MAX_REF_MV_STACK_SIZE {
                self.b.ref_stack_mv[n] = cands;
                self.b.weight_stack[n] = weight;
                self.b.num_mv_found += 1;
            }
            if has_newmv(m.y_mode) {
                self.b.new_mv_count += 1;
            }
        }
    }

    fn sort_stack(&mut self, start: usize, end: usize, is_compound: bool) {
        let _ = is_compound;
        let mut end = end;
        while end > start {
            let mut new_end = start;
            for idx in start + 1..end {
                if self.b.weight_stack[idx - 1] < self.b.weight_stack[idx] {
                    self.b.weight_stack.swap(idx - 1, idx);
                    self.b.ref_stack_mv.swap(idx - 1, idx);
                    new_end = idx;
                }
            }
            end = new_end;
        }
    }

    fn extra_search(&mut self, is_compound: bool) {
        self.b.ref_id_count = [0; 2];
        self.b.ref_diff_count = [0; 2];
        let mut w4 = 16.min(self.b.bw4);
        let mut h4 = 16.min(self.b.bh4);
        w4 = w4.min(self.f.mi_cols - self.b.mi_col);
        h4 = h4.min(self.f.mi_rows - self.b.mi_row);
        let num4x4 = w4.min(h4);
        for pass in 0..2 {
            let mut idx = 0;
            while idx < num4x4 && self.b.num_mv_found < 2 {
                let (mv_row, mv_col) = if pass == 0 {
                    (self.b.mi_row as isize - 1, (self.b.mi_col + idx) as isize)
                } else {
                    ((self.b.mi_row + idx) as isize, self.b.mi_col as isize - 1)
                };
                if !self.is_inside(mv_row, mv_col) {
                    break;
                }
                self.add_extra_mv_candidate(mv_row as usize, mv_col as usize, is_compound);
                let size = self.f.mi(mv_row as usize, mv_col as usize).mi_size;
                idx += if pass == 0 {
                    bw4_of(size)
                } else {
                    bh4_of(size)
                };
            }
        }
        if is_compound {
            let mut combined = [[[0i32; 2]; 2]; 2];
            for list in 0..2 {
                let mut count = 0;
                for idx in 0..self.b.ref_id_count[list] {
                    combined[count][list] = self.b.ref_id_mvs[list][idx];
                    count += 1;
                }
                let mut idx = 0;
                while idx < self.b.ref_diff_count[list] && count < 2 {
                    combined[count][list] = self.b.ref_diff_mvs[list][idx];
                    count += 1;
                    idx += 1;
                }
                while count < 2 {
                    combined[count][list] = self.b.global_mvs[list];
                    count += 1;
                }
            }
            let n = self.b.num_mv_found;
            if n == 1 {
                if combined[0][0] == self.b.ref_stack_mv[0][0]
                    && combined[0][1] == self.b.ref_stack_mv[0][1]
                {
                    self.b.ref_stack_mv[n] = combined[1];
                } else {
                    self.b.ref_stack_mv[n] = combined[0];
                }
                self.b.weight_stack[n] = 2;
                self.b.num_mv_found += 1;
            } else {
                for c in combined.iter() {
                    let n = self.b.num_mv_found;
                    self.b.ref_stack_mv[n] = *c;
                    self.b.weight_stack[n] = 2;
                    self.b.num_mv_found += 1;
                }
            }
        } else {
            for idx in self.b.num_mv_found..2 {
                self.b.ref_stack_mv[idx][0] = self.b.global_mvs[0];
            }
        }
    }

    fn add_extra_mv_candidate(&mut self, mv_row: usize, mv_col: usize, is_compound: bool) {
        let m = *self.f.mi(mv_row, mv_col);
        let sign_bias = &self.hdr.ref_frame_sign_bias;
        if is_compound {
            for cand_list in 0..2 {
                let cand_ref = m.ref_frame[cand_list];
                if cand_ref > INTRA_FRAME {
                    for list in 0..2 {
                        let mut cand = m.mv[cand_list];
                        if cand_ref == self.b.ref_frame[list] && self.b.ref_id_count[list] < 2 {
                            self.b.ref_id_mvs[list][self.b.ref_id_count[list]] = cand;
                            self.b.ref_id_count[list] += 1;
                        } else if self.b.ref_diff_count[list] < 2 {
                            if sign_bias[cand_ref as usize]
                                != sign_bias[self.b.ref_frame[list].max(0) as usize]
                            {
                                cand = [-cand[0], -cand[1]];
                            }
                            self.b.ref_diff_mvs[list][self.b.ref_diff_count[list]] = cand;
                            self.b.ref_diff_count[list] += 1;
                        }
                    }
                }
            }
        } else {
            for cand_list in 0..2 {
                let cand_ref = m.ref_frame[cand_list];
                if cand_ref > INTRA_FRAME {
                    let mut cand = m.mv[cand_list];
                    if sign_bias[cand_ref as usize]
                        != sign_bias[self.b.ref_frame[0].max(0) as usize]
                    {
                        cand = [-cand[0], -cand[1]];
                    }
                    let n = self.b.num_mv_found;
                    if !(0..n).any(|i| self.b.ref_stack_mv[i][0] == cand)
                        && n < MAX_REF_MV_STACK_SIZE
                    {
                        self.b.ref_stack_mv[n][0] = cand;
                        self.b.weight_stack[n] = 2;
                        self.b.num_mv_found += 1;
                    }
                }
            }
        }
    }

    fn context_and_clamping(&mut self, is_compound: bool, num_new: usize) {
        let bw = block_width(self.b.mi_size) as i32;
        let bh = block_height(self.b.mi_size) as i32;
        let n = self.b.num_mv_found;
        for idx in 0..n {
            let mut z = 0;
            if idx + 1 < n {
                let w0 = self.b.weight_stack[idx];
                let w1 = self.b.weight_stack[idx + 1];
                if w0 >= REF_CAT_LEVEL {
                    if w1 < REF_CAT_LEVEL {
                        z = 1;
                    }
                } else {
                    z = 2;
                }
            }
            self.b.drl_ctx_stack[idx] = z;
        }
        for list in 0..1 + usize::from(is_compound) {
            for idx in 0..n {
                let mut mv = self.b.ref_stack_mv[idx][list];
                mv[0] = self.clamp_mv_row(mv[0], MV_BORDER + bh * 8);
                mv[1] = self.clamp_mv_col(mv[1], MV_BORDER + bw * 8);
                self.b.ref_stack_mv[idx][list] = mv;
            }
        }
        let total = self.b.total_matches;
        match self.b.close_matches {
            0 => {
                self.b.new_mv_context = total.min(1);
                self.b.ref_mv_context = total;
            }
            1 => {
                self.b.new_mv_context = 3 - num_new.min(1);
                self.b.ref_mv_context = 2 + total;
            }
            _ => {
                self.b.new_mv_context = 5 - num_new.min(1);
                self.b.ref_mv_context = 5;
            }
        }
    }

    fn clamp_mv_row(&self, mvec: i32, border: i32) -> i32 {
        let bh4 = self.b.bh4 as i32;
        let to_top = -((self.b.mi_row as i32 * 4) * 8);
        let to_bottom = ((self.f.mi_rows as i32 - bh4 - self.b.mi_row as i32) * 4) * 8;
        mvec.clamp(to_top - border, (to_bottom + border).max(to_top - border))
    }

    fn clamp_mv_col(&self, mvec: i32, border: i32) -> i32 {
        let bw4 = self.b.bw4 as i32;
        let to_left = -((self.b.mi_col as i32 * 4) * 8);
        let to_right = ((self.f.mi_cols as i32 - bw4 - self.b.mi_col as i32) * 4) * 8;
        mvec.clamp(to_left - border, (to_right + border).max(to_left - border))
    }

    /// `has_overlappable_candidates`.
    pub fn has_overlappable_candidates(&self) -> bool {
        let b = &self.b;
        if b.avail_u {
            let mut x4 = b.mi_col;
            while x4 < self.f.mi_cols.min(b.mi_col + b.bw4) {
                if self.f.mi(b.mi_row - 1, x4 | 1).ref_frame[0] > INTRA_FRAME {
                    return true;
                }
                x4 += 2;
            }
        }
        if b.avail_l {
            let mut y4 = b.mi_row;
            while y4 < self.f.mi_rows.min(b.mi_row + b.bh4) {
                if self.f.mi(y4 | 1, b.mi_col - 1).ref_frame[0] > INTRA_FRAME {
                    return true;
                }
                y4 += 2;
            }
        }
        false
    }

    /// `find_warp_samples`.
    pub fn find_warp_samples(&mut self) {
        self.b.num_samples = 0;
        self.b.num_samples_scanned = 0;
        let w4 = self.b.bw4;
        let h4 = self.b.bh4;
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let mut do_top_left = true;
        let mut do_top_right = true;
        if self.b.avail_u {
            let src_w = bw4_of(self.f.mi(r - 1, c).mi_size);
            if w4 <= src_w {
                let col_offset = -((c & (src_w - 1)) as isize);
                if col_offset < 0 {
                    do_top_left = false;
                }
                if col_offset + src_w as isize > w4 as isize {
                    do_top_right = false;
                }
                self.add_sample(-1, 0);
            } else {
                let mut i = 0;
                while i < w4.min(self.f.mi_cols - c) {
                    let src_w = bw4_of(self.f.mi(r - 1, c + i).mi_size);
                    let step = w4.min(src_w);
                    self.add_sample(-1, i as isize);
                    i += step;
                }
            }
        }
        if self.b.avail_l {
            let src_h = bh4_of(self.f.mi(r, c - 1).mi_size);
            if h4 <= src_h {
                let row_offset = -((r & (src_h - 1)) as isize);
                if row_offset < 0 {
                    do_top_left = false;
                }
                self.add_sample(0, -1);
            } else {
                let mut i = 0;
                while i < h4.min(self.f.mi_rows - r) {
                    let src_h = bh4_of(self.f.mi(r + i, c - 1).mi_size);
                    let step = h4.min(src_h);
                    self.add_sample(i as isize, -1);
                    i += step;
                }
            }
        }
        if do_top_left {
            self.add_sample(-1, -1);
        }
        if do_top_right && w4.max(h4) <= 16 {
            self.add_sample(-1, w4 as isize);
        }
        if self.b.num_samples == 0 && self.b.num_samples_scanned > 0 {
            self.b.num_samples = 1;
        }
    }

    fn add_sample(&mut self, delta_row: isize, delta_col: isize) {
        if self.b.num_samples_scanned >= LEAST_SQUARES_SAMPLES_MAX {
            return;
        }
        let mv_row = self.b.mi_row as isize + delta_row;
        let mv_col = self.b.mi_col as isize + delta_col;
        if !self.is_inside(mv_row, mv_col) {
            return;
        }
        let m = *self.f.mi(mv_row as usize, mv_col as usize);
        if !m.written || m.ref_frame[0] != self.b.ref_frame[0] || m.ref_frame[1] != NONE {
            return;
        }
        let cand_w4 = bw4_of(m.mi_size);
        let cand_h4 = bh4_of(m.mi_size);
        let cand_row = (mv_row as usize) & !(cand_h4 - 1);
        let cand_col = (mv_col as usize) & !(cand_w4 - 1);
        let mid_y = (cand_row * 4 + cand_h4 * 2) as i32 - 1;
        let mid_x = (cand_col * 4 + cand_w4 * 2) as i32 - 1;
        let threshold =
            (block_width(self.b.mi_size).max(block_height(self.b.mi_size)) as i32).clamp(16, 112);
        let cmv = self.f.mi(cand_row, cand_col).mv[0];
        let diff_row = (cmv[0] - self.b.mv[0][0]).abs();
        let diff_col = (cmv[1] - self.b.mv[0][1]).abs();
        let valid = diff_row + diff_col <= threshold;
        let cand = [mid_y * 8, mid_x * 8, mid_y * 8 + cmv[0], mid_x * 8 + cmv[1]];
        self.b.num_samples_scanned += 1;
        if !valid && self.b.num_samples_scanned > 1 {
            return;
        }
        self.b.cand_list[self.b.num_samples] = cand;
        if valid {
            self.b.num_samples += 1;
        }
    }
}

fn bw4_of(size: u8) -> usize {
    usize::from(NUM_4X4_BLOCKS_WIDE[usize::from(size.min(21))])
}

fn bh4_of(size: u8) -> usize {
    usize::from(NUM_4X4_BLOCKS_HIGH[usize::from(size.min(21))])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_mv_modes_are_the_ones_with_a_new_vector() {
        assert!(has_newmv(NEWMV) && has_newmv(NEW_NEARESTMV) && has_newmv(NEAR_NEWMV));
        assert!(!has_newmv(NEARESTMV) && !has_newmv(GLOBAL_GLOBALMV) && !has_newmv(NEAR_NEARMV));
    }

    #[test]
    fn block_sizes_are_looked_up_safely() {
        assert_eq!((bw4_of(BLOCK_64X64), bh4_of(BLOCK_64X64)), (16, 16));
        assert_eq!(bw4_of(200), bw4_of(21));
    }
}
