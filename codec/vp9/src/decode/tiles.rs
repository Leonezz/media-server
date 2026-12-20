//! Decoding a frame's tiles (specification section 6.4): each tile's superblocks, split into blocks by their
//! partitions, each block's mode info read and then its residual, which predicts the block (intra or inter) and adds
//! its inverse transformed coefficients, one transform block at a time.

use super::syntax::Syntax;
use crate::decode::Vp9Error;
use crate::decode::block::{BLOCK_8X8, BLOCK_INVALID, MiInfo, PrevMv, plane_size};
use crate::decode::bool_decoder::BoolDecoder;
use crate::decode::header::{CompressedHeader, FrameHeader, SEG_LVL_ALT_Q, Segmentation};
use crate::decode::picture::Frame;
use crate::decode::probs::{Counts, Probs};
use crate::decode::tables;
use crate::decode::transform;

/// A reference frame as a block predicts from it: the frame, and how its size compares to this frame's.
pub struct RefFrame<'a> {
    pub frame: &'a Frame,
    /// The reference's size relative to this frame's, in 1/16384ths (`xScale`, `yScale`).
    pub x_scale: i64,
    pub y_scale: i64,
}

/// Everything a frame's blocks are decoded with.
pub struct FrameCtx<'a> {
    pub hdr: &'a FrameHeader,
    pub comp: CompressedHeader,
    pub probs: &'a Probs,
    pub seg: &'a Segmentation,
    pub bit_depth: u8,
    pub ss_x: u8,
    pub ss_y: u8,
    /// Last, golden and alt-ref, for inter frames.
    pub refs: [Option<RefFrame<'a>>; 3],
    /// The previous frame's motion vectors, when they may be used (`UsePrevFrameMvs`).
    pub prev_mvs: Option<&'a [PrevMv]>,
    pub prev_segment_ids: &'a [u8],
    pub frame: &'a mut Frame,
    pub mi: &'a mut [MiInfo],
    pub segment_ids: &'a mut [u8],
    pub counts: &'a mut Counts,
    pub mi_rows: usize,
    pub mi_cols: usize,
    pub mi_col_start: usize,
    pub mi_col_end: usize,
    /// Whether each 4x4 column (per plane) and row (within the superblock row) had coefficients.
    pub above_nonzero: [Vec<u8>; 3],
    pub left_nonzero: [[u8; 16]; 3],
    pub above_partition: Vec<u8>,
    pub left_partition: [u8; 8],
    pub above_seg_pred: Vec<u8>,
    pub left_seg_pred: [u8; 8],
    /// Dequantization factors by segment, plane type (luma, chroma) and DC or AC.
    pub dequant: [[[i32; 2]; 2]; 8],
    pub coefs: Vec<i32>,
    pub token_cache: Vec<u8>,
    pub scratch: crate::decode::inter::Scratch,
    pub inspection: Option<&'a mut crate::decode::inspect::Inspection>,
    pub used_slots: u8,
}

pub(crate) fn q_index(hdr: &FrameHeader, seg: &Segmentation, s: u8) -> i32 {
    if seg.active(s, SEG_LVL_ALT_Q) {
        let data = i32::from(seg.data(s, SEG_LVL_ALT_Q));
        if seg.abs_delta {
            data
        } else {
            i32::from(hdr.base_q_idx) + data
        }
    } else {
        i32::from(hdr.base_q_idx)
    }
    .clamp(0, 255)
}

/// Each segment's dequantization factors (section 8.6.1): luma then chroma, DC then AC.
pub fn dequant_factors(hdr: &FrameHeader, seg: &Segmentation, bit_depth: u8) -> [[[i32; 2]; 2]; 8] {
    let bd_index = usize::from(bit_depth.saturating_sub(8) >> 1).min(2);
    let mut dequant = [[[0i32; 2]; 2]; 8];
    for (s, dq) in dequant.iter_mut().enumerate() {
        let q = q_index(hdr, seg, s as u8);
        let at = |delta: i8| (q + i32::from(delta)).clamp(0, 255) as usize;
        dq[0] = [
            tables::DC_Q[bd_index][at(hdr.delta_q_y_dc)],
            tables::AC_Q[bd_index][at(0)],
        ];
        dq[1] = [
            tables::DC_Q[bd_index][at(hdr.delta_q_uv_dc)],
            tables::AC_Q[bd_index][at(hdr.delta_q_uv_ac)],
        ];
    }
    dequant
}

/// Where tile `n` of `1 << log2` starts, in 8x8 blocks of `mis` (`get_tile_offset`): whole superblocks.
pub fn tile_offset(n: usize, mis: usize, log2: u8) -> usize {
    (((n * mis.div_ceil(8)) >> log2) << 3).min(mis)
}

/// What a frame's decoding writes to.
pub struct Parts<'a> {
    pub frame: &'a mut Frame,
    pub mi: &'a mut [MiInfo],
    pub segment_ids: &'a mut [u8],
    pub counts: &'a mut Counts,
}

/// One block being decoded.
pub struct Block {
    pub mi_row: usize,
    pub mi_col: usize,
    pub size: u8,
    pub avail_u: bool,
    pub avail_l: bool,
    pub above: Option<MiInfo>,
    pub left: Option<MiInfo>,
}

impl<'a> FrameCtx<'a> {
    pub fn new(
        hdr: &'a FrameHeader,
        comp: CompressedHeader,
        probs: &'a Probs,
        seg: &'a Segmentation,
        parts: Parts<'a>,
    ) -> FrameCtx<'a> {
        let Parts {
            frame,
            mi,
            segment_ids,
            counts,
        } = parts;
        let color = frame.color;
        let mi_cols = (frame.width + 7) >> 3;
        let mi_rows = (frame.height + 7) >> 3;
        let sb_cols = mi_cols.div_ceil(8);
        let dequant = dequant_factors(hdr, seg, color.bit_depth);
        FrameCtx {
            hdr,
            comp,
            probs,
            seg,
            bit_depth: color.bit_depth,
            ss_x: color.ss_x,
            ss_y: color.ss_y,
            refs: [None, None, None],
            prev_mvs: None,
            prev_segment_ids: &[],
            frame,
            mi,
            segment_ids,
            counts,
            mi_rows,
            mi_cols,
            mi_col_start: 0,
            mi_col_end: mi_cols,
            above_nonzero: [
                vec![0; sb_cols * 16],
                vec![0; sb_cols * 16],
                vec![0; sb_cols * 16],
            ],
            left_nonzero: [[0; 16]; 3],
            above_partition: vec![0; sb_cols * 8],
            left_partition: [0; 8],
            above_seg_pred: vec![0; sb_cols * 8],
            left_seg_pred: [0; 8],
            dequant,
            coefs: vec![0; 1024],
            token_cache: vec![0; 1024],
            scratch: crate::decode::inter::Scratch::default(),
            inspection: None,
            used_slots: 0,
        }
    }

    /// Decodes every tile, `data` being what follows the compressed header.
    pub fn decode_tiles(
        &mut self,
        c: &mut impl wire_codec::ByteCursor,
        cancel: &mut dyn FnMut() -> bool,
    ) -> Result<(), Vp9Error> {
        let tile_cols = 1usize << self.hdr.tile_cols_log2;
        let tile_rows = 1usize << self.hdr.tile_rows_log2;
        for tile_row in 0..tile_rows {
            for tile_col in 0..tile_cols {
                let id = (tile_row * tile_cols + tile_col) as u32;
                let last = tile_row == tile_rows - 1 && tile_col == tile_cols - 1;
                let size = if last {
                    c.remaining()
                } else {
                    c.u32_be_indexed(Syntax::F.tile_size, id)? as usize
                };
                let row_start = tile_offset(tile_row, self.mi_rows, self.hdr.tile_rows_log2);
                let row_end = tile_offset(tile_row + 1, self.mi_rows, self.hdr.tile_rows_log2);
                self.mi_col_start = tile_offset(tile_col, self.mi_cols, self.hdr.tile_cols_log2);
                self.mi_col_end = tile_offset(tile_col + 1, self.mi_cols, self.hdr.tile_cols_log2);
                super::bool_decoder::partition(c, Syntax::F.tile_data, Some(id), size, |d| {
                    for r in (row_start..row_end).step_by(8) {
                        self.left_nonzero = [[0; 16]; 3];
                        self.left_partition = [0; 8];
                        self.left_seg_pred = [0; 8];
                        for c in (self.mi_col_start..self.mi_col_end).step_by(8) {
                            if cancel() {
                                return Err(Vp9Error::Cancelled);
                            }
                            let sb = d.enter(
                                Syntax::F.superblock,
                                Some(((r / 8) * self.mi_cols.div_ceil(8) + c / 8) as u32),
                            );
                            let result =
                                self.decode_partition(d, r, c, crate::decode::block::BLOCK_64X64);
                            d.exit(sb);
                            result?;
                            if d.exhausted() {
                                return Err(Vp9Error::Truncated);
                            }
                        }
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    fn decode_partition(
        &mut self,
        d: &mut BoolDecoder,
        r: usize,
        c: usize,
        bsize: u8,
    ) -> Result<(), Vp9Error> {
        if r >= self.mi_rows || c >= self.mi_cols {
            return Ok(());
        }
        let scope = d.enter(
            Syntax::F.partition_node,
            Some((r * self.mi_cols + c) as u32),
        );
        let num8x8 = usize::from(tables::NUM_8X8_WIDE[usize::from(bsize)]);
        let half = num8x8 >> 1;
        let has_rows = (r + half) < self.mi_rows;
        let has_cols = (c + half) < self.mi_cols;
        let bsl = usize::from(tables::MI_WIDTH_LOG2[usize::from(bsize)]);
        let boffset = 3 - bsl;
        let above = (self.above_partition[c] >> boffset) & 1;
        let left = (self.left_partition[r & 7] >> boffset) & 1;
        let ctx = bsl * 4 + usize::from(left) * 2 + usize::from(above);
        let probs = if self.hdr.is_intra() {
            &tables::KF_PARTITION_PROBS[ctx]
        } else {
            &self.probs.partition[ctx]
        };
        let partition = if has_rows && has_cols {
            d.tree(Syntax::F.partition, &tables::PARTITION_TREE, probs)
        } else if has_cols {
            if d.read(Syntax::F.partition_horz_or_split, probs[1]) {
                3
            } else {
                1
            }
        } else if has_rows {
            if d.read(Syntax::F.partition_vert_or_split, probs[2]) {
                3
            } else {
                2
            }
        } else {
            3
        };
        if let Some(view) = &mut self.inspection {
            view.partition(boffset, partition);
        }
        self.counts.partition[ctx][usize::from(partition)] += 1;
        let subsize = tables::SUBSIZE[usize::from(partition)][usize::from(bsize)];
        if subsize == BLOCK_INVALID {
            return Err(Vp9Error::Corrupt("a block is split in a way that can't be"));
        }
        if subsize < BLOCK_8X8 || partition == 0 {
            self.decode_block(d, r, c, subsize)?;
        } else if partition == 1 {
            self.decode_block(d, r, c, subsize)?;
            if has_rows {
                self.decode_block(d, r + half, c, subsize)?;
            }
        } else if partition == 2 {
            self.decode_block(d, r, c, subsize)?;
            if has_cols {
                self.decode_block(d, r, c + half, subsize)?;
            }
        } else {
            self.decode_partition(d, r, c, subsize)?;
            self.decode_partition(d, r, c + half, subsize)?;
            self.decode_partition(d, r + half, c, subsize)?;
            self.decode_partition(d, r + half, c + half, subsize)?;
        }
        if bsize == BLOCK_8X8 || partition != 3 {
            let a = 15u8 >> tables::B_WIDTH_LOG2[usize::from(subsize)];
            let l = 15u8 >> tables::B_HEIGHT_LOG2[usize::from(subsize)];
            for i in 0..num8x8 {
                if let Some(p) = self.above_partition.get_mut(c + i) {
                    *p = a;
                }
                self.left_partition[(r + i) & 7] = l;
            }
        }
        d.exit(scope);
        Ok(())
    }

    fn decode_block(
        &mut self,
        d: &mut BoolDecoder,
        r: usize,
        c: usize,
        size: u8,
    ) -> Result<(), Vp9Error> {
        if size >= BLOCK_8X8
            && (self.ss_x == 1 || self.ss_y == 1)
            && plane_size(size, self.ss_x, self.ss_y) == BLOCK_INVALID
        {
            return Err(Vp9Error::Corrupt(
                "a block's chroma has a size that can't be",
            ));
        }
        let avail_u = r > 0;
        let avail_l = c > self.mi_col_start;
        let b = Block {
            mi_row: r,
            mi_col: c,
            size,
            avail_u,
            avail_l,
            above: avail_u.then(|| self.mi[(r - 1) * self.mi_cols + c]),
            left: avail_l.then(|| self.mi[r * self.mi_cols + c - 1]),
        };
        let block = d.enter(Syntax::F.block, Some((r * self.mi_cols + c) as u32));
        let mode = d.enter(Syntax::F.mode_info, None);
        let mut mi = if self.hdr.is_intra() {
            self.intra_frame_mode_info(d, &b)
        } else {
            self.inter_frame_mode_info(d, &b)?
        };
        d.exit(mode);
        if let Some(view) = &mut self.inspection {
            view.block(&b, mi);
        }
        let eob_total = self.residual(d, &b, &mi)?;
        d.exit(block);
        if mi.is_inter() && size >= BLOCK_8X8 && eob_total == 0 {
            mi.skip = true;
        }
        let rows = usize::from(tables::NUM_8X8_HIGH[usize::from(size)]).min(self.mi_rows - r);
        let cols = usize::from(tables::NUM_8X8_WIDE[usize::from(size)]).min(self.mi_cols - c);
        for y in 0..rows {
            let at = (r + y) * self.mi_cols + c;
            self.mi[at..at + cols].fill(mi);
            self.segment_ids[at..at + cols].fill(mi.segment_id);
        }
        Ok(())
    }

    /// Predicts the block and adds its residual, plane by plane; gives how many transform blocks had coefficients.
    fn residual(&mut self, d: &mut BoolDecoder, b: &Block, mi: &MiInfo) -> Result<u32, Vp9Error> {
        let bsize = b.size.max(BLOCK_8X8);
        let mut eob_total = 0;
        let is_inter = mi.is_inter();
        for plane in 0..3 {
            let (sx, sy) = if plane > 0 {
                (self.ss_x, self.ss_y)
            } else {
                (0, 0)
            };
            let tx = if plane > 0 {
                mi.uv_tx_size(self.ss_x, self.ss_y)
            } else {
                mi.tx_size
            };
            let step = 1usize << tx;
            let plane_sz = if plane > 0 {
                plane_size(bsize, sx, sy)
            } else {
                bsize
            };
            let num4x4w = usize::from(
                *tables::NUM_4X4_WIDE
                    .get(usize::from(plane_sz))
                    .unwrap_or(&1),
            );
            let num4x4h = usize::from(
                *tables::NUM_4X4_HIGH
                    .get(usize::from(plane_sz))
                    .unwrap_or(&1),
            );
            let base_x = (b.mi_col * 8) >> sx;
            let base_y = (b.mi_row * 8) >> sy;
            if is_inter {
                if b.size < BLOCK_8X8 {
                    for y in 0..num4x4h {
                        for x in 0..num4x4w {
                            self.predict_inter(
                                plane,
                                (base_x + 4 * x, base_y + 4 * y),
                                (4, 4),
                                y * num4x4w + x,
                                b,
                                mi,
                            )?;
                        }
                    }
                } else {
                    self.predict_inter(
                        plane,
                        (base_x, base_y),
                        (num4x4w * 4, num4x4h * 4),
                        0,
                        b,
                        mi,
                    )?;
                }
            }
            let max_x = (self.mi_cols * 8) >> sx;
            let max_y = (self.mi_rows * 8) >> sy;
            let mut block_idx = 0;
            for y in (0..num4x4h).step_by(step) {
                for x in (0..num4x4w).step_by(step) {
                    let start_x = base_x + 4 * x;
                    let start_y = base_y + 4 * y;
                    let mut nonzero = false;
                    if start_x < max_x && start_y < max_y {
                        let mode = if plane > 0 {
                            mi.uv_mode
                        } else if b.size >= BLOCK_8X8 {
                            mi.y_mode
                        } else {
                            mi.sub_modes[block_idx & 3]
                        };
                        if !is_inter {
                            let edges = crate::decode::intra::Edges {
                                have_left: b.avail_l || x > 0,
                                have_above: b.avail_u || y > 0,
                                not_on_right: x + step < num4x4w,
                                max_x: max_x - 1,
                                max_y: max_y - 1,
                            };
                            let p = &mut self.frame.planes[plane];
                            crate::decode::intra::predict(
                                p,
                                start_x,
                                start_y,
                                tx,
                                mode,
                                &edges,
                                self.bit_depth,
                            );
                        }
                        if let Some(samples) =
                            self.inspection.as_mut().and_then(|v| v.samples.as_mut())
                        {
                            let p = &self.frame.planes[plane];
                            for y in start_y..start_y + step * 4 {
                                let at = y * p.stride + start_x;
                                for i in at..at + step * 4 {
                                    samples.planes[plane][i].prediction = p.data[i];
                                }
                            }
                        }
                        if !mi.skip {
                            let tx_type = crate::decode::inspect::transform_type(
                                plane,
                                tx,
                                self.hdr.lossless,
                                is_inter,
                                mode,
                            );
                            let scope = d.enter(
                                [
                                    Syntax::F.y_transform,
                                    Syntax::F.u_transform,
                                    Syntax::F.v_transform,
                                ][plane],
                                None,
                            );
                            let eob = self.tokens(d, plane, (start_x, start_y), tx, tx_type, mi);
                            d.exit(scope);
                            let eob = eob?;
                            nonzero = eob > 0;
                            if nonzero {
                                eob_total += 1;
                                let p = &mut self.frame.planes[plane];
                                let stride = p.stride;
                                let dst = &mut p.data[start_y * stride + start_x..];
                                let n = u32::from(tx) + 2;
                                let observed = self
                                    .inspection
                                    .as_mut()
                                    .and_then(|v| v.samples.as_mut())
                                    .map(|s| &mut s.planes[plane][start_y * stride + start_x..]);
                                transform::inverse_add(
                                    &mut self.coefs,
                                    n,
                                    tx_type,
                                    self.hdr.lossless,
                                    (dst, stride, observed),
                                    self.bit_depth,
                                );
                            }
                        }
                    }
                    let above = &mut self.above_nonzero[plane];
                    for i in 0..step {
                        if let Some(a) = above.get_mut((start_x >> 2) + i) {
                            *a = u8::from(nonzero);
                        }
                        self.left_nonzero[plane][((start_y >> 2) + i) & 15] = u8::from(nonzero);
                    }
                    block_idx += 1;
                }
            }
        }
        Ok(eob_total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_split_at_whole_superblocks() {
        // 57 blocks across is 8 superblocks: two tiles of 4, then the second ends at the frame's edge
        assert_eq!(
            [
                tile_offset(0, 57, 1),
                tile_offset(1, 57, 1),
                tile_offset(2, 57, 1)
            ],
            [0, 32, 57]
        );
        // Four tile rows of a frame one superblock high: all but the last are empty
        assert_eq!(
            (0..=4).map(|n| tile_offset(n, 9, 2)).collect::<Vec<_>>(),
            vec![0, 0, 8, 8, 9]
        );
    }

    #[test]
    fn segments_change_the_quantizer() {
        let hdr = FrameHeader {
            base_q_idx: 100,
            delta_q_y_dc: -4,
            delta_q_uv_ac: 3,
            ..FrameHeader::default()
        };
        let mut seg = Segmentation {
            enabled: true,
            ..Segmentation::default()
        };
        seg.feature_enabled[1][SEG_LVL_ALT_Q] = true;
        seg.feature_data[1][SEG_LVL_ALT_Q] = -30;
        seg.feature_enabled[2][SEG_LVL_ALT_Q] = true;
        seg.feature_data[2][SEG_LVL_ALT_Q] = 250;
        let dq = dequant_factors(&hdr, &seg, 8);
        assert_eq!(
            dq[0],
            [
                [tables::DC_Q[0][96], tables::AC_Q[0][100]],
                [tables::DC_Q[0][100], tables::AC_Q[0][103]]
            ]
        );
        assert_eq!(dq[1][0], [tables::DC_Q[0][66], tables::AC_Q[0][70]]);
        // Kept to 255, at 10 bits
        let dq = dequant_factors(&hdr, &seg, 10);
        assert_eq!(dq[2][1], [tables::DC_Q[1][255], tables::AC_Q[1][255]]);
        // Absolute values replace the base
        seg.abs_delta = true;
        seg.feature_data[1][SEG_LVL_ALT_Q] = 12;
        assert_eq!(dequant_factors(&hdr, &seg, 8)[1][0][1], tables::AC_Q[0][12]);
    }
}
