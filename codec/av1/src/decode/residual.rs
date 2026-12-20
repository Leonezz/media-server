//! Reading a transform block's coefficients (section 5.11.39): whether it has any, its transform type, where the
//! last one is, and each one's level and sign, with the contexts of section 8.3.2.

use super::syntax::Residual;
use crate::decode::Av1Error;
use crate::decode::consts::*;
use crate::decode::tables::*;
use crate::decode::tile::TileDecoder;

const TX_CLASS_2D: usize = 0;
const TX_CLASS_HORIZ: usize = 1;
const TX_CLASS_VERT: usize = 2;

pub fn tx_class(tx_type: u8) -> usize {
    match tx_type {
        V_DCT | V_ADST | V_FLIPADST => TX_CLASS_VERT,
        H_DCT | H_ADST | H_FLIPADST => TX_CLASS_HORIZ,
        _ => TX_CLASS_2D,
    }
}

/// The scan order for a transform size and type (`get_scan`).
pub fn scan(tx_sz: u8, tx_type: u8) -> &'static [u16] {
    if tx_sz == TX_16X64 {
        return &DEFAULT_SCAN_16X32;
    }
    if tx_sz == TX_64X16 {
        return &DEFAULT_SCAN_32X16;
    }
    if TX_SIZE_SQR_UP[usize::from(tx_sz)] == TX_64X64 {
        return &DEFAULT_SCAN_32X32;
    }
    let class = if tx_type == IDTX {
        TX_CLASS_2D
    } else {
        tx_class(tx_type)
    };
    // Row-preferring scans are for vertical transforms, column-preferring for horizontal ones
    match (class, tx_sz) {
        (TX_CLASS_VERT, 0) => &MROW_SCAN_4X4,
        (TX_CLASS_VERT, 5) => &MROW_SCAN_4X8,
        (TX_CLASS_VERT, 6) => &MROW_SCAN_8X4,
        (TX_CLASS_VERT, 1) => &MROW_SCAN_8X8,
        (TX_CLASS_VERT, 7) => &MROW_SCAN_8X16,
        (TX_CLASS_VERT, 8) => &MROW_SCAN_16X8,
        (TX_CLASS_VERT, 2) => &MROW_SCAN_16X16,
        (TX_CLASS_VERT, 13) => &MROW_SCAN_4X16,
        (TX_CLASS_VERT, _) => &MROW_SCAN_16X4,
        (TX_CLASS_HORIZ, 0) => &MCOL_SCAN_4X4,
        (TX_CLASS_HORIZ, 5) => &MCOL_SCAN_4X8,
        (TX_CLASS_HORIZ, 6) => &MCOL_SCAN_8X4,
        (TX_CLASS_HORIZ, 1) => &MCOL_SCAN_8X8,
        (TX_CLASS_HORIZ, 7) => &MCOL_SCAN_8X16,
        (TX_CLASS_HORIZ, 8) => &MCOL_SCAN_16X8,
        (TX_CLASS_HORIZ, 2) => &MCOL_SCAN_16X16,
        (TX_CLASS_HORIZ, 13) => &MCOL_SCAN_4X16,
        (TX_CLASS_HORIZ, _) => &MCOL_SCAN_16X4,
        (_, 0) => &DEFAULT_SCAN_4X4,
        (_, 5) => &DEFAULT_SCAN_4X8,
        (_, 6) => &DEFAULT_SCAN_8X4,
        (_, 1) => &DEFAULT_SCAN_8X8,
        (_, 7) => &DEFAULT_SCAN_8X16,
        (_, 8) => &DEFAULT_SCAN_16X8,
        (_, 2) => &DEFAULT_SCAN_16X16,
        (_, 9) => &DEFAULT_SCAN_16X32,
        (_, 10) => &DEFAULT_SCAN_32X16,
        (_, 13) => &DEFAULT_SCAN_4X16,
        (_, 14) => &DEFAULT_SCAN_16X4,
        (_, 15) => &DEFAULT_SCAN_8X32,
        (_, 16) => &DEFAULT_SCAN_32X8,
        _ => &DEFAULT_SCAN_32X32,
    }
}

impl TileDecoder<'_> {
    /// `get_tx_set`.
    pub fn get_tx_set(&self, tx_sz: u8) -> u8 {
        let sqr = TX_SIZE_SQR[usize::from(tx_sz)];
        let sqr_up = TX_SIZE_SQR_UP[usize::from(tx_sz)];
        if sqr_up > TX_32X32 {
            return TX_SET_DCTONLY;
        }
        if self.b.is_inter {
            if self.hdr.reduced_tx_set || sqr_up == TX_32X32 {
                TX_SET_INTER_3
            } else if sqr == TX_16X16 {
                TX_SET_INTER_2
            } else {
                TX_SET_INTER_1
            }
        } else if sqr_up == TX_32X32 {
            TX_SET_DCTONLY
        } else if self.hdr.reduced_tx_set || sqr == TX_16X16 {
            TX_SET_INTRA_2
        } else {
            TX_SET_INTRA_1
        }
    }

    fn tx_type_in_set(&self, set: u8, tx_type: u8) -> bool {
        if self.b.is_inter {
            TX_TYPE_IN_SET_INTER[usize::from(set)][usize::from(tx_type)] == 1
        } else {
            TX_TYPE_IN_SET_INTRA[usize::from(set)][usize::from(tx_type)] == 1
        }
    }

    /// `compute_tx_type`.
    pub fn compute_tx_type(&self, plane: usize, tx_sz: u8, block_x: usize, block_y: usize) -> u8 {
        let sqr_up = TX_SIZE_SQR_UP[usize::from(tx_sz)];
        if self.b.lossless || sqr_up > TX_32X32 {
            return DCT_DCT;
        }
        let set = self.get_tx_set(tx_sz);
        let stride = self.f.mi_stride;
        if plane == 0 {
            return self.f.tx_types[block_y * stride + block_x];
        }
        let tx_type = if self.b.is_inter {
            let x4 = self.b.mi_col.max(block_x << self.sub_x);
            let y4 = self.b.mi_row.max(block_y << self.sub_y);
            self.f.tx_types[y4 * stride + x4]
        } else {
            MODE_TO_TXFM[usize::from(self.b.uv_mode.min(13))]
        };
        if self.tx_type_in_set(set, tx_type) {
            tx_type
        } else {
            DCT_DCT
        }
    }

    fn transform_type(&mut self, x4: usize, y4: usize, tx_sz: u8) {
        let set = self.get_tx_set(tx_sz);
        let q = if self.hdr.segmentation_enabled {
            self.hdr
                .qindex(true, self.b.segment_id, self.current_q_index)
        } else {
            self.hdr.base_q_idx
        };
        let sqr = usize::from(TX_SIZE_SQR[usize::from(tx_sz)]);
        let tx_type = if set > 0 && q > 0 {
            if self.b.is_inter {
                match set {
                    TX_SET_INTER_1 => {
                        TX_TYPE_INTER_INV_SET1[self.sd.symbol(
                            Residual::F.inter_tx_type_set1,
                            &mut self.cdf.inter_tx_type_set1[sqr.min(1)],
                        )]
                    }
                    TX_SET_INTER_2 => {
                        TX_TYPE_INTER_INV_SET2[self.sd.symbol(
                            Residual::F.inter_tx_type_set2,
                            &mut self.cdf.inter_tx_type_set2,
                        )]
                    }
                    _ => {
                        TX_TYPE_INTER_INV_SET3[self.sd.symbol(
                            Residual::F.inter_tx_type_set3,
                            &mut self.cdf.inter_tx_type_set3[sqr.min(3)],
                        )]
                    }
                }
            } else {
                let intra_dir = if self.b.use_filter_intra {
                    FILTER_INTRA_MODE_TO_INTRA_DIR[usize::from(self.b.filter_intra_mode.min(4))]
                } else {
                    self.b.y_mode
                };
                let d = usize::from(intra_dir.min(12));
                if set == TX_SET_INTRA_1 {
                    TX_TYPE_INTRA_INV_SET1[self.sd.symbol(
                        Residual::F.intra_tx_type_set1,
                        &mut self.cdf.intra_tx_type_set1[sqr.min(1)][d],
                    )]
                } else {
                    TX_TYPE_INTRA_INV_SET2[self.sd.symbol(
                        Residual::F.intra_tx_type_set2,
                        &mut self.cdf.intra_tx_type_set2[sqr.min(2)][d],
                    )]
                }
            }
        } else {
            DCT_DCT
        };
        self.fill_tx_types(x4, y4, tx_sz, tx_type);
    }

    fn fill_tx_types(&mut self, x4: usize, y4: usize, tx_sz: u8, tx_type: u8) {
        let stride = self.f.mi_stride;
        for j in 0..tx_height(tx_sz) >> 2 {
            for i in 0..tx_width(tx_sz) >> 2 {
                if x4 + i < stride && y4 + j < self.f.mi_alloc_rows {
                    self.f.tx_types[(y4 + j) * stride + x4 + i] = tx_type;
                }
            }
        }
    }

    /// `coeffs`: reads a transform block's coefficients into `quant`, and gives the end of block.
    pub fn coeffs(
        &mut self,
        plane: usize,
        start_x: usize,
        start_y: usize,
        tx_sz: u8,
    ) -> Result<usize, Av1Error> {
        let x4 = start_x >> 2;
        let y4 = start_y >> 2;
        let w4 = tx_width(tx_sz) >> 2;
        let h4 = tx_height(tx_sz) >> 2;
        let tx_sz_ctx = (usize::from(TX_SIZE_SQR[usize::from(tx_sz)])
            + usize::from(TX_SIZE_SQR_UP[usize::from(tx_sz)])
            + 1)
            >> 1;
        let ptype = usize::from(plane > 0);
        let seg_eob = if tx_sz == TX_16X64 || tx_sz == TX_64X16 {
            512
        } else {
            1024.min(tx_width(tx_sz) * tx_height(tx_sz))
        };
        self.quant[..seg_eob].fill(0);
        let mut eob = 0usize;
        let mut cul_level = 0u32;
        let mut dc_category = 0u8;
        let ctx = self.txb_skip_ctx(plane, tx_sz, x4, y4, w4, h4);
        let all_zero = self
            .sd
            .symbol(Residual::F.txb_skip, &mut self.cdf.txb_skip[tx_sz_ctx][ctx])
            == 1;
        if all_zero {
            if plane == 0 {
                self.fill_tx_types(x4, y4, tx_sz, DCT_DCT);
            }
        } else {
            if plane == 0 {
                self.transform_type(x4, y4, tx_sz);
            }
            self.plane_tx_type = self.compute_tx_type(plane, tx_sz, x4, y4);
            let tx_type = self.plane_tx_type;
            let class = tx_class(tx_type);
            let scan = scan(tx_sz, tx_type);
            let eob_multisize = u32::from(TX_WIDTH_LOG2[usize::from(tx_sz)].min(5))
                + u32::from(TX_HEIGHT_LOG2[usize::from(tx_sz)].min(5))
                - 4;
            let ectx = usize::from(class != TX_CLASS_2D);
            let eob_pt = 1 + match eob_multisize {
                0 => self
                    .sd
                    .symbol(Residual::F.eob_pt_16, &mut self.cdf.eob_pt_16[ptype][ectx]),
                1 => self
                    .sd
                    .symbol(Residual::F.eob_pt_32, &mut self.cdf.eob_pt_32[ptype][ectx]),
                2 => self
                    .sd
                    .symbol(Residual::F.eob_pt_64, &mut self.cdf.eob_pt_64[ptype][ectx]),
                3 => self.sd.symbol(
                    Residual::F.eob_pt_128,
                    &mut self.cdf.eob_pt_128[ptype][ectx],
                ),
                4 => self.sd.symbol(
                    Residual::F.eob_pt_256,
                    &mut self.cdf.eob_pt_256[ptype][ectx],
                ),
                5 => self
                    .sd
                    .symbol(Residual::F.eob_pt_512, &mut self.cdf.eob_pt_512[ptype]),
                _ => self
                    .sd
                    .symbol(Residual::F.eob_pt_1024, &mut self.cdf.eob_pt_1024[ptype]),
            };
            eob = if eob_pt < 2 {
                eob_pt
            } else {
                (1 << (eob_pt - 2)) + 1
            };
            let eob_shift = eob_pt as i32 - 3;
            if eob_shift >= 0 {
                let extra = self.sd.symbol(
                    Residual::F.eob_extra,
                    &mut self.cdf.eob_extra[tx_sz_ctx][ptype][(eob_pt - 3).min(8)],
                ) == 1;
                if extra {
                    eob += 1 << eob_shift;
                }
                for i in 1..(eob_pt as i32 - 2).max(0) {
                    let shift = (eob_pt as i32 - 2).max(0) - 1 - i;
                    if self.sd.literal(Residual::F.eob_extra_bit, 1) == 1 {
                        eob += 1 << shift;
                    }
                }
            }
            if eob > seg_eob || eob > scan.len() {
                return Err(Av1Error::Corrupt(
                    "a transform block has more coefficients than it can hold",
                ));
            }
            // Levels, from the last coefficient back
            let adj = ADJUSTED_TX_SIZE[usize::from(tx_sz)];
            let bwl = u32::from(TX_WIDTH_LOG2[usize::from(adj)]);
            let height = tx_height(adj);
            let width = 1usize << bwl;
            for c in (0..eob).rev() {
                let level_scope = self.sd.trace.enter(Residual::F.level, Some(c as u32));
                let pos = usize::from(scan[c]);
                let mut level;
                if c == eob - 1 {
                    let area = height << bwl;
                    let ctx = if c == 0 {
                        0
                    } else if c <= area / 8 {
                        1
                    } else if c <= area / 4 {
                        2
                    } else {
                        3
                    };
                    level = self.sd.symbol(
                        Residual::F.coeff_base_eob,
                        &mut self.cdf.coeff_base_eob[tx_sz_ctx][ptype][ctx],
                    ) as u32
                        + 1;
                } else {
                    let ctx = self.coeff_base_ctx(tx_sz, class, bwl, width, height, pos);
                    level = self.sd.symbol(
                        Residual::F.coeff_base,
                        &mut self.cdf.coeff_base[tx_sz_ctx][ptype][ctx],
                    ) as u32;
                }
                if level > 2 {
                    let ctx = self.coeff_br_ctx(class, bwl, width, height, pos);
                    for _ in 0..4 {
                        let br = self.sd.symbol(
                            Residual::F.coeff_br,
                            &mut self.cdf.coeff_br[tx_sz_ctx.min(3)][ptype][ctx],
                        ) as u32;
                        level += br;
                        if br < 3 {
                            break;
                        }
                    }
                }
                self.quant[pos] = level as i32;
                self.sd.trace.exit(level_scope);
            }
            // Signs and the larger levels
            for c in 0..eob {
                let pos = usize::from(scan[c]);
                let mut sign = false;
                if self.quant[pos] != 0 {
                    let sign_scope = self
                        .sd
                        .trace
                        .enter(Residual::F.sign_and_magnitude, Some(c as u32));
                    if c == 0 {
                        let ctx = self.dc_sign_ctx(plane, x4, y4, w4, h4);
                        sign = self
                            .sd
                            .symbol(Residual::F.dc_sign, &mut self.cdf.dc_sign[ptype][ctx])
                            == 1;
                    } else {
                        sign = self.sd.literal(Residual::F.sign_bit, 1) == 1;
                    }

                    if self.quant[pos] > 14 {
                        let mut length = 0;
                        loop {
                            length += 1;
                            if self.sd.literal(Residual::F.golomb_prefix, 1) == 1 {
                                break;
                            }
                            if length > 32 {
                                self.sd.trace.invalid(
                                    Residual::F.golomb_prefix,
                                    "coefficient magnitude exceeds 32 bits",
                                );
                                self.sd.trace.exit(sign_scope);
                                return Err(Av1Error::Corrupt("a coefficient's size is too long"));
                            }
                        }
                        let mut x = 1u32;
                        for _ in (0..length - 1).rev() {
                            x = (x << 1) | self.sd.literal(Residual::F.golomb_suffix, 1);
                        }
                        self.quant[pos] = (x as i64 + 14).min(i64::from(i32::MAX)) as i32;
                    }
                    self.sd.trace.exit(sign_scope);
                }
                if pos == 0 && self.quant[pos] > 0 {
                    dc_category = if sign { 1 } else { 2 };
                }
                self.quant[pos] &= 0xfffff;
                cul_level += self.quant[pos] as u32;
                if sign {
                    self.quant[pos] = -self.quant[pos];
                }
            }
            cul_level = cul_level.min(63);
        }
        for i in 0..w4 {
            if let Some(v) = self.above_level_ctx[plane].get_mut(x4 + i) {
                *v = cul_level as u8;
                self.above_dc_ctx[plane][x4 + i] = dc_category;
            }
        }
        for i in 0..h4 {
            if let Some(v) = self.left_level_ctx[plane].get_mut(y4 + i) {
                *v = cul_level as u8;
                self.left_dc_ctx[plane][y4 + i] = dc_category;
            }
        }
        Ok(eob)
    }

    fn txb_skip_ctx(
        &self,
        plane: usize,
        tx_sz: u8,
        x4: usize,
        y4: usize,
        w4: usize,
        h4: usize,
    ) -> usize {
        let mut max_x4 = self.f.mi_cols;
        let mut max_y4 = self.f.mi_rows;
        if plane > 0 {
            max_x4 >>= self.sub_x;
            max_y4 >>= self.sub_y;
        }
        let w = tx_width(tx_sz);
        let h = tx_height(tx_sz);
        let (sx, sy) = if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        };
        let bsize = plane_residual_size(self.b.mi_size, sx, sy);
        let bw = block_width(bsize);
        let bh = block_height(bsize);
        let above = &self.above_level_ctx[plane];
        let left = &self.left_level_ctx[plane];
        if plane == 0 {
            let mut top = 0u8;
            let mut lft = 0u8;
            for k in 0..w4 {
                if x4 + k < max_x4 {
                    top = top.max(above[x4 + k]);
                }
            }
            for k in 0..h4 {
                if y4 + k < max_y4 {
                    lft = lft.max(left[y4 + k]);
                }
            }
            let (top, lft) = (usize::from(top), usize::from(lft));
            if bw == w && bh == h {
                0
            } else if top == 0 && lft == 0 {
                1
            } else if top == 0 || lft == 0 {
                2 + usize::from(top.max(lft) > 3)
            } else if top.max(lft) <= 3 {
                4
            } else if top.min(lft) <= 3 {
                5
            } else {
                6
            }
        } else {
            let mut a = 0u8;
            let mut l = 0u8;
            for i in 0..w4 {
                if x4 + i < max_x4 {
                    a |= above[x4 + i] | self.above_dc_ctx[plane][x4 + i];
                }
            }
            for i in 0..h4 {
                if y4 + i < max_y4 {
                    l |= left[y4 + i] | self.left_dc_ctx[plane][y4 + i];
                }
            }
            let mut ctx = usize::from(a != 0) + usize::from(l != 0) + 7;
            if bw * bh > w * h {
                ctx += 3;
            }
            ctx
        }
    }

    fn dc_sign_ctx(&self, plane: usize, x4: usize, y4: usize, w4: usize, h4: usize) -> usize {
        let mut max_x4 = self.f.mi_cols;
        let mut max_y4 = self.f.mi_rows;
        if plane > 0 {
            max_x4 >>= self.sub_x;
            max_y4 >>= self.sub_y;
        }
        let mut dc_sign = 0i32;
        for k in 0..w4 {
            if x4 + k < max_x4 {
                match self.above_dc_ctx[plane][x4 + k] {
                    1 => dc_sign -= 1,
                    2 => dc_sign += 1,
                    _ => {}
                }
            }
        }
        for k in 0..h4 {
            if y4 + k < max_y4 {
                match self.left_dc_ctx[plane][y4 + k] {
                    1 => dc_sign -= 1,
                    2 => dc_sign += 1,
                    _ => {}
                }
            }
        }
        match dc_sign.cmp(&0) {
            std::cmp::Ordering::Less => 1,
            std::cmp::Ordering::Greater => 2,
            std::cmp::Ordering::Equal => 0,
        }
    }

    #[inline]
    fn coeff_base_ctx(
        &self,
        tx_sz: u8,
        class: usize,
        bwl: u32,
        width: usize,
        height: usize,
        pos: usize,
    ) -> usize {
        let row = pos >> bwl;
        let col = pos - (row << bwl);
        let mut mag = 0i32;
        for off in SIG_REF_DIFF_OFFSET[class].iter() {
            let ref_row = row + usize::from(off[0]);
            let ref_col = col + usize::from(off[1]);
            if ref_row < height && ref_col < width {
                mag += self.quant[(ref_row << bwl) + ref_col].abs().min(3);
            }
        }
        let ctx = ((mag + 1) >> 1).min(4) as usize;
        if class == TX_CLASS_2D {
            if row == 0 && col == 0 {
                return 0;
            }
            return ctx
                + usize::from(COEFF_BASE_CTX_OFFSET[usize::from(tx_sz)][row.min(4)][col.min(4)]);
        }
        let idx = if class == TX_CLASS_VERT { row } else { col };
        ctx + usize::from(COEFF_BASE_POS_CTX_OFFSET[idx.min(2)])
    }

    #[inline]
    fn coeff_br_ctx(
        &self,
        class: usize,
        bwl: u32,
        width: usize,
        height: usize,
        pos: usize,
    ) -> usize {
        let row = pos >> bwl;
        let col = pos - (row << bwl);
        let mut mag = 0i32;
        for off in MAG_REF_OFFSET_WITH_TX_CLASS[class].iter() {
            let ref_row = row + usize::from(off[0]);
            let ref_col = col + usize::from(off[1]);
            if ref_row < height && ref_col < width {
                mag += self.quant[ref_row * width + ref_col].min(15);
            }
        }
        let mag = ((mag + 1) >> 1).min(6) as usize;
        if pos == 0 {
            mag
        } else if class == TX_CLASS_2D {
            if row < 2 && col < 2 {
                mag + 7
            } else {
                mag + 14
            }
        } else if class == TX_CLASS_HORIZ {
            if col == 0 { mag + 7 } else { mag + 14 }
        } else if row == 0 {
            mag + 7
        } else {
            mag + 14
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_classes_follow_the_one_dimensional_types() {
        assert_eq!(tx_class(V_DCT), TX_CLASS_VERT);
        assert_eq!(tx_class(H_FLIPADST), TX_CLASS_HORIZ);
        assert_eq!(tx_class(ADST_ADST), TX_CLASS_2D);
        assert_eq!(tx_class(IDTX), TX_CLASS_2D);
    }

    #[test]
    fn scans_cover_every_position_once() {
        for tx in 0..19u8 {
            let types: &[u8] = if TX_SIZE_SQR_UP[usize::from(tx)] <= TX_16X16 {
                &[DCT_DCT, IDTX, V_DCT, H_DCT]
            } else {
                &[DCT_DCT, IDTX]
            };
            for &ty in types {
                let s = scan(tx, ty);
                let n = (tx_width(tx) * tx_height(tx)).min(1024).min(
                    if tx == TX_16X64 || tx == TX_64X16 {
                        512
                    } else {
                        1024
                    },
                );
                assert_eq!(s.len(), n, "tx {tx}");
                let mut seen = vec![false; n];
                for &p in s {
                    assert!(!seen[usize::from(p)]);
                    seen[usize::from(p)] = true;
                }
            }
        }
        // A vertical transform reads row by row
        assert_eq!(&scan(TX_4X4, V_DCT)[..5], &[0, 1, 2, 3, 4]);
        assert_eq!(&scan(TX_4X4, H_DCT)[..5], &[0, 4, 8, 12, 1]);
    }
}
