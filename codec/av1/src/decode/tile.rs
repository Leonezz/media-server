//! Decoding a tile (section 5.11): superblocks split into blocks by partitions, each block's mode info, palette
//! colours and transform sizes read, then predicted and its residual added, transform block by transform block.

use super::syntax::Tile;
use crate::decode::Av1Error;
use crate::decode::cdfs::Cdfs;
use crate::decode::consts::*;
use crate::decode::frame::{FrameState, Mv};
use crate::decode::frame_header::FrameHeader;
use crate::decode::refs::RefSlot;
use crate::decode::sequence::SequenceHeader;
use crate::decode::symbol::SymbolDecoder;
use crate::decode::tables::*;

/// The tile's bounds in 4x4 blocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct TileBounds {
    pub row_start: usize,
    pub row_end: usize,
    pub col_start: usize,
    pub col_end: usize,
}

/// Everything the specification keeps for the block being decoded.
#[derive(Clone, Debug, Default)]
pub struct Block {
    pub mi_row: usize,
    pub mi_col: usize,
    pub mi_size: u8,
    pub bw4: usize,
    pub bh4: usize,
    pub has_chroma: bool,
    pub avail_u: bool,
    pub avail_l: bool,
    pub avail_u_chroma: bool,
    pub avail_l_chroma: bool,
    pub skip: bool,
    pub skip_mode: bool,
    pub is_inter: bool,
    pub use_intrabc: bool,
    pub segment_id: usize,
    pub lossless: bool,
    pub y_mode: u8,
    pub uv_mode: u8,
    pub angle_delta_y: i32,
    pub angle_delta_uv: i32,
    pub use_filter_intra: bool,
    pub filter_intra_mode: u8,
    pub cfl_alpha_u: i32,
    pub cfl_alpha_v: i32,
    pub palette_size_y: usize,
    pub palette_size_uv: usize,
    pub palette_colors_y: [u16; 8],
    pub palette_colors_u: [u16; 8],
    pub palette_colors_v: [u16; 8],
    pub ref_frame: [i8; 2],
    pub mv: [Mv; 2],
    pub pred_mv: [Mv; 2],
    pub interp_filter: [u8; 2],
    pub motion_mode: u8,
    pub interintra: bool,
    pub interintra_mode: u8,
    pub wedge_interintra: bool,
    pub wedge_index: usize,
    pub wedge_sign: usize,
    pub mask_type: bool,
    pub compound_type: u8,
    pub comp_group_idx: u8,
    pub compound_idx: u8,
    pub tx_size: u8,
    pub max_luma_w: usize,
    pub max_luma_h: usize,
    // Neighbours, for the inter frame mode info contexts
    pub left_ref_frame: [i8; 2],
    pub above_ref_frame: [i8; 2],
    pub left_intra: bool,
    pub above_intra: bool,
    pub left_single: bool,
    pub above_single: bool,
    // Motion vector prediction
    pub ref_mv_idx: usize,
    pub num_mv_found: usize,
    pub new_mv_count: usize,
    pub ref_stack_mv: [[Mv; 2]; MAX_REF_MV_STACK_SIZE + 1],
    pub weight_stack: [u32; MAX_REF_MV_STACK_SIZE + 1],
    pub global_mvs: [Mv; 2],
    pub new_mv_context: usize,
    pub ref_mv_context: usize,
    pub zero_mv_context: usize,
    pub drl_ctx_stack: [usize; MAX_REF_MV_STACK_SIZE + 1],
    pub found_match: bool,
    pub close_matches: usize,
    pub total_matches: usize,
    pub ref_id_count: [usize; 2],
    pub ref_diff_count: [usize; 2],
    pub ref_id_mvs: [[Mv; 2]; 2],
    pub ref_diff_mvs: [[Mv; 2]; 2],
    // Local warp
    pub num_samples: usize,
    pub num_samples_scanned: usize,
    pub cand_list: [[i32; 4]; LEAST_SQUARES_SAMPLES_MAX],
    pub local_warp_params: [i32; 6],
    pub local_valid: bool,
}

/// `BlockDecoded`'s size: a 128x128 superblock in 4x4 blocks, and a border of one all round.
pub const BD_SIZE: usize = 34;

pub struct TileDecoder<'a> {
    pub seq: &'a SequenceHeader,
    pub hdr: &'a FrameHeader,
    pub f: &'a mut FrameState,
    pub refs: &'a [RefSlot; 8],
    pub sd: SymbolDecoder<'a>,
    pub cdf: &'a mut Cdfs,
    pub t: TileBounds,
    pub b: Block,
    pub sub_x: usize,
    pub sub_y: usize,
    pub num_planes: usize,
    pub bit_depth: u32,
    pub current_q_index: i32,
    pub delta_lf: [i32; FRAME_LF_COUNT],
    pub read_deltas: bool,
    pub ref_sgr_xqd: [[i32; 2]; 3],
    pub ref_lr_wiener: [[[i32; 3]; 2]; 3],
    pub block_decoded: [[bool; BD_SIZE * BD_SIZE]; 3],
    pub above_level_ctx: [Vec<u8>; 3],
    pub above_dc_ctx: [Vec<u8>; 3],
    pub left_level_ctx: [Vec<u8>; 3],
    pub left_dc_ctx: [Vec<u8>; 3],
    pub above_seg_pred_ctx: Vec<u8>,
    pub left_seg_pred_ctx: Vec<u8>,
    /// Palette colour index maps for the block, 64x64 at most (plus 2 rows and columns for small chroma).
    pub color_map_y: Vec<u8>,
    pub color_map_uv: Vec<u8>,
    /// The coefficients being read (`Quant`) and their dequantized values (`Dequant`).
    pub quant: Vec<i32>,
    pub plane_tx_type: u8,
    /// Scratch space for prediction and transforms.
    pub scratch: crate::decode::inter::Scratch,
}

pub const COLOR_MAP_STRIDE: usize = 68;

impl<'a> TileDecoder<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        seq: &'a SequenceHeader,
        hdr: &'a FrameHeader,
        f: &'a mut FrameState,
        refs: &'a [RefSlot; 8],
        data: &'a [u8],
        cdf: &'a mut Cdfs,
        t: TileBounds,
    ) -> TileDecoder<'a> {
        let cols = f.mi_stride;
        let rows = f.mi_alloc_rows;
        TileDecoder {
            seq,
            hdr,
            sd: SymbolDecoder::new(data, hdr.disable_cdf_update),
            refs,
            cdf,
            t,
            b: Block::default(),
            sub_x: usize::from(seq.color_config.subsampling_x),
            sub_y: usize::from(seq.color_config.subsampling_y),
            num_planes: seq.color_config.num_planes(),
            bit_depth: u32::from(seq.color_config.bit_depth.as_u8()),
            current_q_index: hdr.base_q_idx,
            delta_lf: [0; FRAME_LF_COUNT],
            read_deltas: false,
            ref_sgr_xqd: [[0; 2]; 3],
            ref_lr_wiener: [[[0; 3]; 2]; 3],
            block_decoded: [[false; BD_SIZE * BD_SIZE]; 3],
            above_level_ctx: [vec![0; cols], vec![0; cols], vec![0; cols]],
            above_dc_ctx: [vec![0; cols], vec![0; cols], vec![0; cols]],
            left_level_ctx: [vec![0; rows], vec![0; rows], vec![0; rows]],
            left_dc_ctx: [vec![0; rows], vec![0; rows], vec![0; rows]],
            above_seg_pred_ctx: vec![0; cols],
            left_seg_pred_ctx: vec![0; rows],
            color_map_y: vec![0; COLOR_MAP_STRIDE * COLOR_MAP_STRIDE],
            color_map_uv: vec![0; COLOR_MAP_STRIDE * COLOR_MAP_STRIDE],
            quant: vec![0; 1024],
            plane_tx_type: 0,
            scratch: crate::decode::inter::Scratch::default(),
            f,
        }
    }

    pub fn sb_size(&self) -> u8 {
        if self.seq.tools.use_128x128_superblock {
            BLOCK_128X128
        } else {
            BLOCK_64X64
        }
    }

    /// `is_inside`: whether a 4x4 block position is inside this tile.
    #[inline]
    pub fn is_inside(&self, r: isize, c: isize) -> bool {
        c >= self.t.col_start as isize
            && c < self.t.col_end as isize
            && r >= self.t.row_start as isize
            && r < self.t.row_end as isize
    }

    #[inline]
    pub fn bd(&self, plane: usize, y: isize, x: isize) -> bool {
        let (y, x) = ((y + 1) as usize, (x + 1) as usize);
        if y >= BD_SIZE || x >= BD_SIZE {
            return false;
        }
        self.block_decoded[plane][y * BD_SIZE + x]
    }

    #[inline]
    fn set_bd(&mut self, plane: usize, y: isize, x: isize, v: bool) {
        let (y, x) = ((y + 1) as usize, (x + 1) as usize);
        if y < BD_SIZE && x < BD_SIZE {
            self.block_decoded[plane][y * BD_SIZE + x] = v;
        }
    }

    /// `decode_tile`.
    pub fn decode_tile(&mut self, cancelled: &mut dyn FnMut() -> bool) -> Result<(), Av1Error> {
        for p in 0..3 {
            self.above_level_ctx[p].fill(0);
            self.above_dc_ctx[p].fill(0);
        }
        self.above_seg_pred_ctx.fill(0);
        self.delta_lf = [0; FRAME_LF_COUNT];
        for plane in 0..self.num_planes {
            for pass in 0..2 {
                self.ref_sgr_xqd[plane][pass] = SGRPROJ_XQD_MID[pass];
                for i in 0..3 {
                    self.ref_lr_wiener[plane][pass][i] = WIENER_TAPS_MID[i];
                }
            }
        }
        let sb_size = self.sb_size();
        let sb4 = bw4(sb_size);
        let mut sb_index = 0;
        let mut r = self.t.row_start;
        while r < self.t.row_end {
            for p in 0..3 {
                self.left_level_ctx[p].fill(0);
                self.left_dc_ctx[p].fill(0);
            }
            self.left_seg_pred_ctx.fill(0);
            let mut c = self.t.col_start;
            while c < self.t.col_end {
                crate::decode::inspect::check(cancelled)?;
                self.read_deltas = self.hdr.delta_q_present;
                // clear_cdef
                self.f.set_cdef_idx(r, c, -1);
                if self.seq.tools.use_128x128_superblock {
                    self.f.set_cdef_idx(r, c + 16, -1);
                    self.f.set_cdef_idx(r + 16, c, -1);
                    self.f.set_cdef_idx(r + 16, c + 16, -1);
                }
                self.clear_block_decoded_flags(r, c, sb4);
                let token = self.sd.trace.enter(Tile::F.superblock, Some(sb_index));
                sb_index += 1;
                self.read_lr(r, c, sb_size);
                let result = self.decode_partition(r, c, sb_size);
                self.sd.trace.exit(token);
                result?;
                if self.sd.overrun() {
                    return Err(Av1Error::Truncated);
                }
                c += sb4;
            }
            r += sb4;
        }
        Ok(())
    }

    fn clear_block_decoded_flags(&mut self, r: usize, c: usize, sb4: usize) {
        for plane in 0..self.num_planes {
            let (sx, sy) = if plane > 0 {
                (self.sub_x, self.sub_y)
            } else {
                (0, 0)
            };
            let sb_w4 = ((self.t.col_end - c) >> sx) as isize;
            let sb_h4 = ((self.t.row_end - r) >> sy) as isize;
            for y in -1..=((sb4 >> sy) as isize) {
                for x in -1..=((sb4 >> sx) as isize) {
                    let v = if y < 0 && x < sb_w4 {
                        true
                    } else {
                        x < 0 && y < sb_h4
                    };
                    self.set_bd(plane, y, x, v);
                }
            }
            self.set_bd(plane, (sb4 >> sy) as isize, -1, false);
        }
    }

    fn decode_partition(&mut self, r: usize, c: usize, bsize: u8) -> Result<(), Av1Error> {
        if r >= self.f.mi_rows || c >= self.f.mi_cols {
            return Ok(());
        }
        let scope = self.sd.trace.enter(Tile::F.partition_tree, None);
        let result = self.partition_tree_syntax(r, c, bsize);
        self.sd.trace.exit(scope);
        result
    }

    fn partition_tree_syntax(&mut self, r: usize, c: usize, bsize: u8) -> Result<(), Av1Error> {
        let avail_u = self.is_inside(r as isize - 1, c as isize);
        let avail_l = self.is_inside(r as isize, c as isize - 1);
        let num4x4 = bw4(bsize);
        let half = num4x4 >> 1;
        let quarter = half >> 1;
        let has_rows = (r + half) < self.f.mi_rows;
        let has_cols = (c + half) < self.f.mi_cols;
        let partition = if bsize < BLOCK_8X8 {
            PARTITION_NONE
        } else {
            let bsl = MI_WIDTH_LOG2[usize::from(bsize)];
            let above = avail_u && MI_WIDTH_LOG2[usize::from(self.f.mi(r - 1, c).mi_size)] < bsl;
            let left = avail_l && MI_HEIGHT_LOG2[usize::from(self.f.mi(r, c - 1).mi_size)] < bsl;
            let ctx = usize::from(left) * 2 + usize::from(above);
            if has_rows && has_cols {
                let cdf: &mut [u16] = match bsl {
                    1 => &mut self.cdf.partition_w8[ctx],
                    2 => &mut self.cdf.partition_w16[ctx],
                    3 => &mut self.cdf.partition_w32[ctx],
                    4 => &mut self.cdf.partition_w64[ctx],
                    _ => &mut self.cdf.partition_w128[ctx],
                };
                self.sd.symbol(Tile::F.partition, cdf) as u8
            } else if has_cols || has_rows {
                let pc: &[u16] = match bsl {
                    1 => &self.cdf.partition_w8[ctx],
                    2 => &self.cdf.partition_w16[ctx],
                    3 => &self.cdf.partition_w32[ctx],
                    4 => &self.cdf.partition_w64[ctx],
                    _ => &self.cdf.partition_w128[ctx],
                };
                let p = |i: u8| -> i32 {
                    let i = usize::from(i);
                    if i >= pc.len() - 1 {
                        0
                    } else {
                        i32::from(pc[i]) - i32::from(pc[i - 1])
                    }
                };
                let mut psum;
                if has_cols {
                    // split_or_horz
                    psum = p(PARTITION_VERT)
                        + p(PARTITION_SPLIT)
                        + p(PARTITION_HORZ_A)
                        + p(PARTITION_VERT_A)
                        + p(PARTITION_VERT_B);
                    if bsize != BLOCK_128X128 {
                        psum += p(PARTITION_VERT_4);
                    }
                } else {
                    // split_or_vert
                    psum = p(PARTITION_HORZ)
                        + p(PARTITION_SPLIT)
                        + p(PARTITION_HORZ_A)
                        + p(PARTITION_HORZ_B)
                        + p(PARTITION_VERT_A);
                    if bsize != BLOCK_128X128 {
                        psum += p(PARTITION_HORZ_4);
                    }
                }
                let mut cdf = [(32768 - psum).clamp(0, 32768) as u16, 32768, 0];
                let split = self.sd.symbol(Tile::F.split_partition, &mut cdf) == 1;
                if split {
                    PARTITION_SPLIT
                } else if has_cols {
                    PARTITION_HORZ
                } else {
                    PARTITION_VERT
                }
            } else {
                PARTITION_SPLIT
            }
        };
        let sub_size = PARTITION_SUBSIZE[usize::from(partition)][usize::from(bsize)];
        let split_size = PARTITION_SUBSIZE[usize::from(PARTITION_SPLIT)][usize::from(bsize)];
        if sub_size == BLOCK_INVALID
            || plane_residual_size(sub_size, self.sub_x, self.sub_y) == BLOCK_INVALID
        {
            return Err(Av1Error::Corrupt(
                "a block is split into sizes that can't be",
            ));
        }
        if let Some(trace) = &mut self.f.inspection {
            trace.partition(num4x4 * 4, partition);
        }
        match partition {
            PARTITION_NONE => self.decode_block(r, c, sub_size)?,
            PARTITION_HORZ => {
                self.decode_block(r, c, sub_size)?;
                if has_rows {
                    self.decode_block(r + half, c, sub_size)?;
                }
            }
            PARTITION_VERT => {
                self.decode_block(r, c, sub_size)?;
                if has_cols {
                    self.decode_block(r, c + half, sub_size)?;
                }
            }
            PARTITION_SPLIT => {
                self.decode_partition(r, c, sub_size)?;
                self.decode_partition(r, c + half, sub_size)?;
                self.decode_partition(r + half, c, sub_size)?;
                self.decode_partition(r + half, c + half, sub_size)?;
            }
            PARTITION_HORZ_A => {
                self.decode_block(r, c, split_size)?;
                self.decode_block(r, c + half, split_size)?;
                self.decode_block(r + half, c, sub_size)?;
            }
            PARTITION_HORZ_B => {
                self.decode_block(r, c, sub_size)?;
                self.decode_block(r + half, c, split_size)?;
                self.decode_block(r + half, c + half, split_size)?;
            }
            PARTITION_VERT_A => {
                self.decode_block(r, c, split_size)?;
                self.decode_block(r + half, c, split_size)?;
                self.decode_block(r, c + half, sub_size)?;
            }
            PARTITION_VERT_B => {
                self.decode_block(r, c, sub_size)?;
                self.decode_block(r, c + half, split_size)?;
                self.decode_block(r + half, c + half, split_size)?;
            }
            PARTITION_HORZ_4 => {
                for i in 0..4 {
                    if i < 3 || r + quarter * 3 < self.f.mi_rows {
                        self.decode_block(r + quarter * i, c, sub_size)?;
                    }
                }
            }
            _ => {
                for i in 0..4 {
                    if i < 3 || c + quarter * 3 < self.f.mi_cols {
                        self.decode_block(r, c + quarter * i, sub_size)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn decode_block(&mut self, r: usize, c: usize, sub_size: u8) -> Result<(), Av1Error> {
        let scope = self.sd.trace.enter(Tile::F.block, None);
        let result = self.block_syntax(r, c, sub_size);
        self.sd.trace.exit(scope);
        result
    }

    fn block_syntax(&mut self, r: usize, c: usize, sub_size: u8) -> Result<(), Av1Error> {
        let bw = bw4(sub_size);
        let bh = bh4(sub_size);
        let mut b = std::mem::take(&mut self.b);
        b.mi_row = r;
        b.mi_col = c;
        b.mi_size = sub_size;
        b.bw4 = bw;
        b.bh4 = bh;
        b.has_chroma = if (bh == 1 && self.sub_y == 1 && (r & 1) == 0)
            || (bw == 1 && self.sub_x == 1 && (c & 1) == 0)
        {
            false
        } else {
            self.num_planes > 1
        };
        b.avail_u = self.is_inside(r as isize - 1, c as isize);
        b.avail_l = self.is_inside(r as isize, c as isize - 1);
        b.avail_u_chroma = b.avail_u;
        b.avail_l_chroma = b.avail_l;
        if b.has_chroma {
            if self.sub_y == 1 && bh == 1 {
                b.avail_u_chroma = self.is_inside(r as isize - 2, c as isize);
            }
            if self.sub_x == 1 && bw == 1 {
                b.avail_l_chroma = self.is_inside(r as isize, c as isize - 2);
            }
        } else {
            b.avail_u_chroma = false;
            b.avail_l_chroma = false;
        }
        self.b = b;
        let mode = self.sd.trace.enter(Tile::F.mode_info, None);
        let result = self.mode_info();
        self.sd.trace.exit(mode);
        result?;
        self.palette_tokens();
        self.read_block_tx_size();
        if self.b.skip {
            self.reset_block_context();
        }
        self.store_block_info();
        if let Some(trace) = &mut self.f.inspection {
            trace.block(
                &self.b,
                self.hdr
                    .qindex(false, self.b.segment_id, self.current_q_index),
            );
        }
        self.compute_prediction()?;
        self.residual()?;
        Ok(())
    }

    /// Writes the block's mode info into the frame's per-4x4 arrays.
    fn store_block_info(&mut self) {
        let b = &self.b;
        let is_compound = b.ref_frame[1] > INTRA_FRAME;
        let info = crate::decode::frame::MiInfo {
            ref_frame: b.ref_frame,
            mv: if b.is_inter {
                [b.mv[0], if is_compound { b.mv[1] } else { [0, 0] }]
            } else {
                [[0, 0]; 2]
            },
            y_mode: b.y_mode,
            uv_mode: b.uv_mode,
            mi_size: b.mi_size,
            segment_id: b.segment_id as u8,
            palette_size: [b.palette_size_y as u8, b.palette_size_uv as u8],
            interp_filter: b.interp_filter,
            comp_group_idx: b.comp_group_idx,
            compound_idx: b.compound_idx,
            delta_lf: [
                self.delta_lf[0] as i8,
                self.delta_lf[1] as i8,
                self.delta_lf[2] as i8,
                self.delta_lf[3] as i8,
            ],
            is_inter: b.is_inter,
            skip: b.skip,
            skip_mode: b.skip_mode,
            written: true,
        };
        let colors = [b.palette_colors_y, b.palette_colors_u];
        let stride = self.f.mi_stride;
        let rows = (b.mi_row + b.bh4).min(self.f.mi_alloc_rows);
        let cols = (b.mi_col + b.bw4).min(stride);
        let keep_uv = !(b.ref_frame[0] == INTRA_FRAME && b.has_chroma);
        for y in b.mi_row..rows {
            for x in b.mi_col..cols {
                let i = y * stride + x;
                let old_uv = self.f.mi[i].uv_mode;
                self.f.mi[i] = info;
                if keep_uv {
                    self.f.mi[i].uv_mode = old_uv;
                }
                self.f.segment_ids[i] = b.segment_id as u8;
                self.f.palette_colors[i] = colors;
            }
        }
    }

    fn reset_block_context(&mut self) {
        let b = &self.b;
        for plane in 0..1 + 2 * usize::from(b.has_chroma) {
            let (sx, sy) = if plane > 0 {
                (self.sub_x, self.sub_y)
            } else {
                (0, 0)
            };
            for i in (b.mi_col >> sx)..((b.mi_col + b.bw4) >> sx) {
                if i < self.above_level_ctx[plane].len() {
                    self.above_level_ctx[plane][i] = 0;
                    self.above_dc_ctx[plane][i] = 0;
                }
            }
            for i in (b.mi_row >> sy)..((b.mi_row + b.bh4) >> sy) {
                if i < self.left_level_ctx[plane].len() {
                    self.left_level_ctx[plane][i] = 0;
                    self.left_dc_ctx[plane][i] = 0;
                }
            }
        }
    }

    /// `compute_prediction`: inter and inter-intra prediction for the whole block (intra prediction happens per
    /// transform block).
    fn compute_prediction(&mut self) -> Result<(), Av1Error> {
        let sb_mask = if self.seq.tools.use_128x128_superblock {
            31
        } else {
            15
        };
        let sub_row = (self.b.mi_row & sb_mask) as isize;
        let sub_col = (self.b.mi_col & sb_mask) as isize;
        let planes = 1 + 2 * usize::from(self.b.has_chroma);
        for plane in 0..planes {
            let (sx, sy) = if plane > 0 {
                (self.sub_x, self.sub_y)
            } else {
                (0, 0)
            };
            let plane_sz = plane_residual_size(self.b.mi_size, sx, sy);
            let n4w = bw4(plane_sz);
            let n4h = bh4(plane_sz);
            let log2w = 2 + u32::from(MI_WIDTH_LOG2[usize::from(plane_sz)]);
            let log2h = 2 + u32::from(MI_HEIGHT_LOG2[usize::from(plane_sz)]);
            let base_x = (self.b.mi_col >> sx) * 4;
            let base_y = (self.b.mi_row >> sy) * 4;
            let mut cand_row = (self.b.mi_row >> sy) << sy;
            let mut cand_col = (self.b.mi_col >> sx) << sx;
            let is_inter_intra = self.b.is_inter && self.b.ref_frame[1] == INTRA_FRAME;
            if is_inter_intra {
                let mode = match self.b.interintra_mode {
                    II_DC_PRED => DC_PRED,
                    II_V_PRED => V_PRED,
                    II_H_PRED => H_PRED,
                    _ => SMOOTH_PRED,
                };
                let have_ar = self.bd(plane, (sub_row >> sy) - 1, (sub_col >> sx) + n4w as isize);
                let have_bl = self.bd(plane, (sub_row >> sy) + n4h as isize, (sub_col >> sx) - 1);
                let (al, au) = if plane == 0 {
                    (self.b.avail_l, self.b.avail_u)
                } else {
                    (self.b.avail_l_chroma, self.b.avail_u_chroma)
                };
                self.predict_intra(
                    plane, base_x, base_y, al, au, have_ar, have_bl, mode, log2w, log2h,
                );
            }
            if self.b.is_inter {
                let mut pred_w = block_width(self.b.mi_size) >> sx;
                let mut pred_h = block_height(self.b.mi_size) >> sy;
                let mut some_use_intra = false;
                for r in 0..(n4h << sy) {
                    for c in 0..(n4w << sx) {
                        if self.f.mi(cand_row + r, cand_col + c).ref_frame[0] == INTRA_FRAME {
                            some_use_intra = true;
                        }
                    }
                }
                if some_use_intra {
                    pred_w = n4w * 4;
                    pred_h = n4h * 4;
                    cand_row = self.b.mi_row;
                    cand_col = self.b.mi_col;
                }
                let mut r = 0;
                let mut y = 0;
                while y < n4h * 4 {
                    let mut c = 0;
                    let mut x = 0;
                    while x < n4w * 4 {
                        self.predict_inter(
                            plane,
                            base_x + x,
                            base_y + y,
                            pred_w,
                            pred_h,
                            cand_row + r,
                            cand_col + c,
                        )?;
                        x += pred_w;
                        c += 1;
                    }
                    y += pred_h;
                    r += 1;
                }
            }
        }
        Ok(())
    }

    /// `get_tx_size`: the transform size for a plane of the block.
    pub fn get_tx_size(&self, plane: usize, tx_size: u8) -> u8 {
        if plane == 0 {
            return tx_size;
        }
        let uv_tx = MAX_TX_SIZE_RECT
            [usize::from(plane_residual_size(self.b.mi_size, self.sub_x, self.sub_y))];
        if tx_width(uv_tx) == 64 || tx_height(uv_tx) == 64 {
            if tx_width(uv_tx) == 16 {
                return TX_16X32;
            }
            if tx_height(uv_tx) == 16 {
                return TX_32X16;
            }
            return TX_32X32;
        }
        uv_tx
    }

    /// `residual`: each plane's transform blocks, in 64x64 chunks.
    fn residual(&mut self) -> Result<(), Av1Error> {
        let sb_mask = if self.seq.tools.use_128x128_superblock {
            31
        } else {
            15
        };
        let _ = sb_mask;
        let width_chunks = (block_width(self.b.mi_size) >> 6).max(1);
        let height_chunks = (block_height(self.b.mi_size) >> 6).max(1);
        let mi_size_chunk = if width_chunks > 1 || height_chunks > 1 {
            BLOCK_64X64
        } else {
            self.b.mi_size
        };
        for chunk_y in 0..height_chunks {
            for chunk_x in 0..width_chunks {
                let mi_row_chunk = self.b.mi_row + (chunk_y << 4);
                let mi_col_chunk = self.b.mi_col + (chunk_x << 4);
                for plane in 0..1 + 2 * usize::from(self.b.has_chroma) {
                    let tx_sz = if self.b.lossless {
                        TX_4X4
                    } else {
                        self.get_tx_size(plane, self.b.tx_size)
                    };
                    let step_x = tx_width(tx_sz) >> 2;
                    let step_y = tx_height(tx_sz) >> 2;
                    let (sx, sy) = if plane > 0 {
                        (self.sub_x, self.sub_y)
                    } else {
                        (0, 0)
                    };
                    let plane_sz = plane_residual_size(mi_size_chunk, sx, sy);
                    let n4w = bw4(plane_sz);
                    let n4h = bh4(plane_sz);
                    let base_x = (mi_col_chunk >> sx) * 4;
                    let base_y = (mi_row_chunk >> sy) * 4;
                    if self.b.is_inter && !self.b.lossless && plane == 0 {
                        self.transform_tree(base_x, base_y, n4w * 4, n4h * 4)?;
                    } else {
                        let base_x_block = (self.b.mi_col >> sx) * 4;
                        let base_y_block = (self.b.mi_row >> sy) * 4;
                        let mut y = 0;
                        while y < n4h {
                            let mut x = 0;
                            while x < n4w {
                                self.transform_block(
                                    plane,
                                    base_x_block,
                                    base_y_block,
                                    tx_sz,
                                    x + ((chunk_x << 4) >> sx),
                                    y + ((chunk_y << 4) >> sy),
                                )?;
                                x += step_x;
                            }
                            y += step_y;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn transform_tree(
        &mut self,
        start_x: usize,
        start_y: usize,
        w: usize,
        h: usize,
    ) -> Result<(), Av1Error> {
        let max_x = self.f.mi_cols * 4;
        let max_y = self.f.mi_rows * 4;
        if start_x >= max_x || start_y >= max_y {
            return Ok(());
        }
        let row = start_y >> 2;
        let col = start_x >> 2;
        let luma_tx = self.f.inter_tx_sizes[row * self.f.mi_stride + col];
        let luma_w = tx_width(luma_tx);
        let luma_h = tx_height(luma_tx);
        if w <= luma_w && h <= luma_h {
            let tx_sz = find_tx_size(w, h);
            self.transform_block(0, start_x, start_y, tx_sz, 0, 0)?;
        } else if w > h {
            self.transform_tree(start_x, start_y, w / 2, h)?;
            self.transform_tree(start_x + w / 2, start_y, w / 2, h)?;
        } else if w < h {
            self.transform_tree(start_x, start_y, w, h / 2)?;
            self.transform_tree(start_x, start_y + h / 2, w, h / 2)?;
        } else {
            self.transform_tree(start_x, start_y, w / 2, h / 2)?;
            self.transform_tree(start_x + w / 2, start_y, w / 2, h / 2)?;
            self.transform_tree(start_x, start_y + h / 2, w / 2, h / 2)?;
            self.transform_tree(start_x + w / 2, start_y + h / 2, w / 2, h / 2)?;
        }
        Ok(())
    }

    fn transform_block(
        &mut self,
        plane: usize,
        base_x: usize,
        base_y: usize,
        tx_sz: u8,
        x: usize,
        y: usize,
    ) -> Result<(), Av1Error> {
        let start_x = base_x + 4 * x;
        let start_y = base_y + 4 * y;
        let (sx, sy) = if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        };
        let row = (start_y << sy) >> 2;
        let col = (start_x << sx) >> 2;
        let sb_mask = if self.seq.tools.use_128x128_superblock {
            31
        } else {
            15
        };
        let sub_row = (row & sb_mask) as isize;
        let sub_col = (col & sb_mask) as isize;
        let step_x = tx_width(tx_sz) >> 2;
        let step_y = tx_height(tx_sz) >> 2;
        let max_x = (self.f.mi_cols * 4) >> sx;
        let max_y = (self.f.mi_rows * 4) >> sy;
        if start_x >= max_x || start_y >= max_y {
            return Ok(());
        }
        let mut edges = crate::decode::inspect::Edges::default();
        if !self.b.is_inter {
            if (plane == 0 && self.b.palette_size_y > 0)
                || (plane != 0 && self.b.palette_size_uv > 0)
            {
                self.predict_palette(plane, start_x, start_y, x, y, tx_sz);
            } else {
                let is_cfl = plane > 0 && self.b.uv_mode == UV_CFL_PRED;
                let mode = if plane == 0 {
                    self.b.y_mode
                } else if is_cfl {
                    DC_PRED
                } else {
                    self.b.uv_mode
                };
                let log2w = u32::from(TX_WIDTH_LOG2[usize::from(tx_sz)]);
                let log2h = u32::from(TX_HEIGHT_LOG2[usize::from(tx_sz)]);
                let (al, au) = if plane == 0 {
                    (self.b.avail_l, self.b.avail_u)
                } else {
                    (self.b.avail_l_chroma, self.b.avail_u_chroma)
                };
                let have_ar = self.bd(
                    plane,
                    (sub_row >> sy) - 1,
                    (sub_col >> sx) + step_x as isize,
                );
                let have_bl = self.bd(
                    plane,
                    (sub_row >> sy) + step_y as isize,
                    (sub_col >> sx) - 1,
                );
                edges = crate::decode::inspect::Edges {
                    left: al || x > 0,
                    above: au || y > 0,
                    above_right: have_ar,
                    below_left: have_bl,
                    enabled: self.seq.tools.enable_intra_edge_filter,
                    filter_type: self.f.inspection.is_some() && self.filter_type(plane),
                    max_luma: [self.b.max_luma_w as u16, self.b.max_luma_h as u16],
                };
                self.predict_intra(
                    plane,
                    start_x,
                    start_y,
                    al || x > 0,
                    au || y > 0,
                    have_ar,
                    have_bl,
                    mode,
                    log2w,
                    log2h,
                );
                if is_cfl {
                    self.predict_chroma_from_luma(plane, start_x, start_y, tx_sz);
                }
            }
            if plane == 0 {
                self.b.max_luma_w = start_x + step_x * 4;
                self.b.max_luma_h = start_y + step_y * 4;
            }
        }
        if let Some(samples) = self.f.inspection.as_mut().and_then(|i| i.samples.as_mut()) {
            samples.predictor(&self.f.cur, plane, start_x, start_y, tx_sz);
        }
        let eob = if self.b.skip {
            0
        } else {
            let scope = self.sd.trace.enter(Tile::F.transform, None);
            let result = self.coeffs(plane, start_x, start_y, tx_sz);
            self.sd.trace.exit(scope);
            result?
        };
        if let Some(trace) = &mut self.f.inspection {
            trace.transform(
                plane,
                (start_x, start_y),
                tx_sz,
                (eob > 0).then_some(self.plane_tx_type),
                eob,
                edges,
            );
        }
        if eob > 0 {
            self.reconstruct(plane, start_x, start_y, tx_sz);
        }
        let stride = self.f.mi_stride;
        for i in 0..step_y {
            for j in 0..step_x {
                let (ry, cx) = ((row >> sy) + i, (col >> sx) + j);
                if let Some(v) = self.f.lf_tx_sizes[plane].get_mut(ry * stride + cx)
                    && cx < stride
                {
                    *v = tx_sz;
                }
                self.set_bd(
                    plane,
                    (sub_row >> sy) + i as isize,
                    (sub_col >> sx) + j as isize,
                    true,
                );
            }
        }
        Ok(())
    }

    /// `read_cdef`.
    pub fn read_cdef(&mut self) {
        let b = &self.b;
        if b.skip
            || self.hdr.coded_lossless
            || !self.seq.tools.enable_cdef
            || self.hdr.allow_intrabc
        {
            return;
        }
        let r = b.mi_row & !15;
        let c = b.mi_col & !15;
        if self.f.cdef_idx_at(r, c) == -1 {
            let v = self.sd.literal(Tile::F.cdef_idx, self.hdr.cdef_bits) as i8;
            let (w4, h4) = (b.bw4, b.bh4);
            let mut i = r;
            while i < r + h4 {
                let mut j = c;
                while j < c + w4 {
                    self.f.set_cdef_idx(i, j, v);
                    j += 16;
                }
                i += 16;
            }
        }
    }

    /// `read_lr`: the loop restoration units whose top-left corner is in this superblock.
    fn read_lr(&mut self, r: usize, c: usize, bsize: u8) {
        if self.hdr.allow_intrabc {
            return;
        }
        let w = bw4(bsize);
        let h = bh4(bsize);
        for plane in 0..self.num_planes {
            if self.hdr.frame_restoration_type[plane] == RESTORE_NONE {
                continue;
            }
            let (sx, sy) = if plane > 0 {
                (self.sub_x, self.sub_y)
            } else {
                (0, 0)
            };
            let unit_size = self.hdr.loop_restoration_size[plane];
            let unit_rows = self.f.lr_rows[plane];
            let unit_cols = self.f.lr_cols[plane];
            let unit_row_start = (r * (4 >> sy)).div_ceil(unit_size);
            let unit_row_end = unit_rows.min(((r + h) * (4 >> sy)).div_ceil(unit_size));
            let (numerator, denominator) = if self.hdr.use_superres {
                (
                    (4 >> sx) * self.hdr.superres_denom as usize,
                    unit_size * SUPERRES_NUM as usize,
                )
            } else {
                (4 >> sx, unit_size)
            };
            let unit_col_start = (c * numerator).div_ceil(denominator);
            let unit_col_end = unit_cols.min(((c + w) * numerator).div_ceil(denominator));
            for unit_row in unit_row_start..unit_row_end {
                for unit_col in unit_col_start..unit_col_end {
                    let unit = self.sd.trace.enter(Tile::F.restoration_unit, None);
                    self.read_lr_unit(plane, unit_row, unit_col);
                    self.sd.trace.exit(unit);
                }
            }
        }
    }

    fn read_lr_unit(&mut self, plane: usize, unit_row: usize, unit_col: usize) {
        let kind = match self.hdr.frame_restoration_type[plane] {
            RESTORE_WIENER => {
                if self.sd.symbol(Tile::F.use_wiener, &mut self.cdf.use_wiener) == 1 {
                    RESTORE_WIENER
                } else {
                    RESTORE_NONE
                }
            }
            RESTORE_SGRPROJ => {
                if self
                    .sd
                    .symbol(Tile::F.use_sgrproj, &mut self.cdf.use_sgrproj)
                    == 1
                {
                    RESTORE_SGRPROJ
                } else {
                    RESTORE_NONE
                }
            }
            _ => self
                .sd
                .symbol(Tile::F.restoration_type, &mut self.cdf.restoration_type)
                as u8,
        };
        let mut unit = crate::decode::frame::LrUnit {
            kind,
            ..Default::default()
        };
        if kind == RESTORE_WIENER {
            for pass in 0..2 {
                let first = if plane > 0 { 1 } else { 0 };
                for j in first..3 {
                    let min = WIENER_TAPS_MIN[j];
                    let max = WIENER_TAPS_MAX[j];
                    let k = WIENER_TAPS_K[j] as u32;
                    let v = self.decode_signed_subexp_with_ref_bool(
                        min,
                        max + 1,
                        k,
                        self.ref_lr_wiener[plane][pass][j],
                    );
                    unit.wiener[pass][j] = v;
                    self.ref_lr_wiener[plane][pass][j] = v;
                }
            }
        } else if kind == RESTORE_SGRPROJ {
            let set = self.sd.literal(Tile::F.lr_sgr_set, 4) as usize;
            unit.sgr_set = set;
            for i in 0..2 {
                let radius = SGR_PARAMS[set][i * 2];
                let min = SGRPROJ_XQD_MIN[i];
                let max = SGRPROJ_XQD_MAX[i];
                let v = if radius != 0 {
                    self.decode_signed_subexp_with_ref_bool(
                        min,
                        max + 1,
                        4,
                        self.ref_sgr_xqd[plane][i],
                    )
                } else if i == 1 {
                    ((1 << 7) - self.ref_sgr_xqd[plane][0]).clamp(min, max)
                } else {
                    0
                };
                unit.sgr_xqd[i] = v;
                self.ref_sgr_xqd[plane][i] = v;
            }
        }
        let i = unit_row * self.f.lr_cols[plane] + unit_col;
        if let Some(u) = self.f.lr[plane].get_mut(i) {
            *u = unit;
        }
    }

    fn decode_signed_subexp_with_ref_bool(&mut self, low: i32, high: i32, k: u32, r: i32) -> i32 {
        let mx = high - low;
        let r = r - low;
        let v = self.decode_subexp_bool(mx, k);
        let x = if (r << 1) <= mx {
            crate::decode::frame_header::inverse_recenter(r, v)
        } else {
            mx - 1 - crate::decode::frame_header::inverse_recenter(mx - 1 - r, v)
        };
        x + low
    }

    fn decode_subexp_bool(&mut self, num_syms: i32, k: u32) -> i32 {
        let mut i = 0;
        let mut mk = 0;
        loop {
            let b2 = if i > 0 { k + i - 1 } else { k };
            let a = 1i32 << b2;
            if num_syms <= mk + 3 * a {
                return self
                    .sd
                    .ns(Tile::F.subexp_final, (num_syms - mk).max(0) as u32)
                    as i32
                    + mk;
            } else if self.sd.literal(Tile::F.subexp_more, 1) == 1 {
                i += 1;
                mk += a;
            } else {
                return self.sd.literal(Tile::F.subexp_value, b2) as i32 + mk;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::frame::FrameBuf;

    struct Setup {
        seq: SequenceHeader,
        hdr: FrameHeader,
        st: FrameState,
        refs: [RefSlot; 8],
        cdf: Box<Cdfs>,
    }

    /// An intra frame of 128x64, all default tools, in one tile.
    fn setup() -> Setup {
        let mut seq = crate::decode::sequence::test_sequence();
        seq.color_config.bit_depth = crate::seq::Av1BitDepth::try_from_u8(8).unwrap();
        seq.color_config.subsampling_x = true;
        seq.color_config.subsampling_y = true;
        let mut hdr = FrameHeader {
            frame_width: 128,
            frame_height: 64,
            upscaled_width: 128,
            mi_cols: 32,
            mi_rows: 16,
            ..Default::default()
        };
        hdr.frame_is_intra = true;
        hdr.base_q_idx = 100;
        hdr.tx_mode = TX_MODE_LARGEST;
        let st = FrameState::new(FrameBuf::new(128, 64, 64, 3, 1, 1, 8), 16, 32, 16);
        Setup {
            seq,
            hdr,
            st,
            refs: std::array::from_fn(|_| RefSlot::default()),
            cdf: Cdfs::new(100),
        }
    }

    #[test]
    fn block_decoded_flags_mark_the_edges_of_the_superblock() {
        let mut s = setup();
        let bounds = TileBounds {
            row_start: 0,
            row_end: 16,
            col_start: 0,
            col_end: 32,
        };
        let mut td = TileDecoder::new(&s.seq, &s.hdr, &mut s.st, &s.refs, &[], &mut s.cdf, bounds);
        td.clear_block_decoded_flags(0, 0, 16);
        // The row above and the column to the left count as decoded, inside the tile
        assert!(td.bd(0, -1, 0) && td.bd(0, -1, 15) && td.bd(0, -1, 16));
        assert!(td.bd(0, 0, -1) && td.bd(0, 15, -1));
        // Below the superblock's bottom-left, and inside it, nothing is decoded yet
        assert!(!td.bd(0, 16, -1));
        assert!(!td.bd(0, 0, 0) && !td.bd(1, 3, 3));
        // Chroma has half as many 4x4 blocks
        assert!(td.bd(1, -1, 7) && !td.bd(1, 8, -1));
    }

    #[test]
    fn positions_outside_the_tile_are_not_inside() {
        let mut s = setup();
        let bounds = TileBounds {
            row_start: 0,
            row_end: 16,
            col_start: 16,
            col_end: 32,
        };
        let td = TileDecoder::new(&s.seq, &s.hdr, &mut s.st, &s.refs, &[], &mut s.cdf, bounds);
        assert!(td.is_inside(0, 16) && td.is_inside(15, 31));
        assert!(
            !td.is_inside(-1, 16)
                && !td.is_inside(0, 15)
                && !td.is_inside(16, 20)
                && !td.is_inside(3, 32)
        );
    }

    #[test]
    fn chroma_transform_sizes_follow_the_block() {
        let mut s = setup();
        let bounds = TileBounds {
            row_start: 0,
            row_end: 16,
            col_start: 0,
            col_end: 32,
        };
        let mut td = TileDecoder::new(&s.seq, &s.hdr, &mut s.st, &s.refs, &[], &mut s.cdf, bounds);
        td.b.mi_size = BLOCK_64X64;
        assert_eq!(td.get_tx_size(0, TX_64X64), TX_64X64);
        assert_eq!(td.get_tx_size(1, TX_64X64), TX_32X32);
        // 16x64 luma is 8x32 chroma
        td.b.mi_size = 20;
        assert_eq!(td.get_tx_size(2, TX_16X64), 15);
    }

    #[test]
    fn a_tile_of_zeros_decodes_without_error() {
        let mut s = setup();
        let bounds = TileBounds {
            row_start: 0,
            row_end: 16,
            col_start: 0,
            col_end: 32,
        };
        let data = [0u8; 64];
        let mut td = TileDecoder::new(
            &s.seq, &s.hdr, &mut s.st, &s.refs, &data, &mut s.cdf, bounds,
        );
        let result = td.decode_tile(&mut || false);
        // Zeros read as some blocks; either they fit in the data or the tile is found to end too soon
        assert!(matches!(result, Ok(()) | Err(Av1Error::Truncated)));
        assert!(s.st.mi(0, 0).written);
    }
}
