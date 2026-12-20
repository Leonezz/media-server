//! A block's mode info (sections 5.11.5 to 5.11.33): segment, skip, quantizer and loop filter deltas, intra
//! modes and their angles, CfL, palettes, filter intra, transform sizes, reference frames, motion vectors and
//! the inter tools (motion modes, inter-intra, compound types, interpolation filters).

use super::syntax::Mode;
use crate::decode::Av1Error;
use crate::decode::consts::*;
use crate::decode::tables::*;
use crate::decode::tile::{COLOR_MAP_STRIDE, TileDecoder};

fn neg_deinterleave(diff: i32, r: i32, max: i32) -> i32 {
    if r == 0 {
        return diff;
    }
    if r >= max - 1 {
        return max - diff - 1;
    }
    if 2 * r < max {
        if diff <= 2 * r {
            if diff & 1 == 1 {
                return r + ((diff + 1) >> 1);
            } else {
                return r - (diff >> 1);
            }
        }
        diff
    } else {
        if diff <= 2 * (max - r - 1) {
            if diff & 1 == 1 {
                return r + ((diff + 1) >> 1);
            } else {
                return r - (diff >> 1);
            }
        }
        max - (diff + 1)
    }
}

pub fn is_directional_mode(mode: u8) -> bool {
    (V_PRED..=D67_PRED).contains(&mode)
}

fn check_backward(r: i8) -> bool {
    (BWDREF_FRAME..=ALTREF_FRAME).contains(&r)
}

fn ref_count_ctx(c0: usize, c1: usize) -> usize {
    match c0.cmp(&c1) {
        std::cmp::Ordering::Less => 0,
        std::cmp::Ordering::Equal => 1,
        std::cmp::Ordering::Greater => 2,
    }
}

impl TileDecoder<'_> {
    pub fn mode_info(&mut self) -> Result<(), Av1Error> {
        if self.hdr.frame_is_intra {
            self.intra_frame_mode_info()
        } else {
            self.inter_frame_mode_info()
        }
    }

    fn intra_frame_mode_info(&mut self) -> Result<(), Av1Error> {
        self.b.skip = false;
        if self.hdr.seg_id_pre_skip {
            self.intra_segment_id();
        }
        self.b.skip_mode = false;
        self.read_skip();
        if !self.hdr.seg_id_pre_skip {
            self.intra_segment_id();
        }
        self.read_cdef();
        self.read_delta_qindex();
        self.read_delta_lf();
        self.read_deltas = false;
        self.b.ref_frame = [INTRA_FRAME, NONE];
        self.b.use_intrabc =
            self.hdr.allow_intrabc && self.sd.symbol(Mode::F.intrabc, &mut self.cdf.intrabc) == 1;
        self.reset_inter_fields();
        if self.b.use_intrabc {
            self.b.is_inter = true;
            self.b.y_mode = DC_PRED;
            self.b.uv_mode = DC_PRED;
            self.b.motion_mode = SIMPLE;
            self.b.compound_type = COMPOUND_AVERAGE;
            self.b.palette_size_y = 0;
            self.b.palette_size_uv = 0;
            self.b.interp_filter = [BILINEAR, BILINEAR];
            self.b.use_filter_intra = false;
            self.b.angle_delta_y = 0;
            self.b.angle_delta_uv = 0;
            self.find_mv_stack(false);
            self.assign_mv(false)?;
        } else {
            self.b.is_inter = false;
            let above = if self.b.avail_u {
                self.f.mi(self.b.mi_row - 1, self.b.mi_col).y_mode
            } else {
                DC_PRED
            };
            let left = if self.b.avail_l {
                self.f.mi(self.b.mi_row, self.b.mi_col - 1).y_mode
            } else {
                DC_PRED
            };
            let actx = usize::from(INTRA_MODE_CONTEXT[usize::from(above.min(12))]);
            let lctx = usize::from(INTRA_MODE_CONTEXT[usize::from(left.min(12))]);
            self.b.y_mode = self.sd.symbol(
                Mode::F.intra_frame_y_mode,
                &mut self.cdf.intra_frame_y_mode[actx][lctx],
            ) as u8;
            self.intra_mode_info_rest();
        }
        Ok(())
    }

    /// Clears what an intra block leaves unset but later reads may look at.
    fn reset_inter_fields(&mut self) {
        let b = &mut self.b;
        b.interintra = false;
        b.motion_mode = SIMPLE;
        b.compound_type = COMPOUND_AVERAGE;
        b.comp_group_idx = 0;
        b.compound_idx = 1;
        b.interp_filter = [EIGHTTAP, EIGHTTAP];
        b.mv = [[0, 0]; 2];
        b.skip_mode = b.skip_mode && b.is_inter;
    }

    /// The part of intra mode info after the luma mode, shared by intra and inter frames.
    fn intra_mode_info_rest(&mut self) {
        self.intra_angle_info_y();
        if self.b.has_chroma {
            let cfl_allowed = if self.b.lossless
                && plane_residual_size(self.b.mi_size, self.sub_x, self.sub_y) == BLOCK_4X4
            {
                true
            } else {
                !self.b.lossless
                    && block_width(self.b.mi_size).max(block_height(self.b.mi_size)) <= 32
            };
            let ym = usize::from(self.b.y_mode);
            self.b.uv_mode = if cfl_allowed {
                self.sd.symbol(
                    Mode::F.uv_mode_cfl_allowed,
                    &mut self.cdf.uv_mode_cfl_allowed[ym],
                ) as u8
            } else {
                self.sd.symbol(
                    Mode::F.uv_mode_cfl_not_allowed,
                    &mut self.cdf.uv_mode_cfl_not_allowed[ym],
                ) as u8
            };
            if self.b.uv_mode == UV_CFL_PRED {
                self.read_cfl_alphas();
            }
            self.intra_angle_info_uv();
        } else {
            self.b.uv_mode = DC_PRED;
            self.b.angle_delta_uv = 0;
        }
        self.b.palette_size_y = 0;
        self.b.palette_size_uv = 0;
        if self.b.mi_size >= BLOCK_8X8
            && block_width(self.b.mi_size) <= 64
            && block_height(self.b.mi_size) <= 64
            && self.hdr.allow_screen_content_tools
        {
            self.palette_mode_info();
        }
        self.filter_intra_mode_info();
    }

    fn intra_segment_id(&mut self) {
        if self.hdr.segmentation_enabled {
            self.read_segment_id();
        } else {
            self.b.segment_id = 0;
        }
        self.b.lossless = self.hdr.lossless_array[self.b.segment_id];
    }

    fn read_segment_id(&mut self) {
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let stride = self.f.mi_stride;
        let prev_ul = if self.b.avail_u && self.b.avail_l {
            i32::from(self.f.segment_ids[(r - 1) * stride + c - 1])
        } else {
            -1
        };
        let prev_u = if self.b.avail_u {
            i32::from(self.f.segment_ids[(r - 1) * stride + c])
        } else {
            -1
        };
        let prev_l = if self.b.avail_l {
            i32::from(self.f.segment_ids[r * stride + c - 1])
        } else {
            -1
        };
        let pred = if prev_u == -1 {
            if prev_l == -1 { 0 } else { prev_l }
        } else if prev_l == -1 || prev_ul == prev_u {
            prev_u
        } else {
            prev_l
        };
        if self.b.skip {
            self.b.segment_id = pred as usize;
        } else {
            let ctx = if prev_ul < 0 {
                0
            } else if prev_ul == prev_u && prev_ul == prev_l {
                2
            } else if prev_ul == prev_u || prev_ul == prev_l || prev_u == prev_l {
                1
            } else {
                0
            };
            let s = self
                .sd
                .symbol(Mode::F.segment_id, &mut self.cdf.segment_id[ctx])
                as i32;
            let id = neg_deinterleave(s, pred, i32::from(self.hdr.last_active_seg_id) + 1);
            self.b.segment_id = id.clamp(0, 7) as usize;
        }
    }

    fn read_skip_mode(&mut self) {
        let sid = self.b.segment_id;
        if self.hdr.seg_feature_active(sid, SEG_LVL_SKIP)
            || self.hdr.seg_feature_active(sid, SEG_LVL_REF_FRAME)
            || self.hdr.seg_feature_active(sid, SEG_LVL_GLOBALMV)
            || !self.hdr.skip_mode_present
            || block_width(self.b.mi_size) < 8
            || block_height(self.b.mi_size) < 8
        {
            self.b.skip_mode = false;
        } else {
            let mut ctx = 0;
            if self.b.avail_u {
                ctx += usize::from(self.f.mi(self.b.mi_row - 1, self.b.mi_col).skip_mode);
            }
            if self.b.avail_l {
                ctx += usize::from(self.f.mi(self.b.mi_row, self.b.mi_col - 1).skip_mode);
            }
            self.b.skip_mode = self
                .sd
                .symbol(Mode::F.skip_mode, &mut self.cdf.skip_mode[ctx])
                == 1;
        }
    }

    fn read_skip(&mut self) {
        if self.hdr.seg_id_pre_skip && self.hdr.seg_feature_active(self.b.segment_id, SEG_LVL_SKIP)
        {
            self.b.skip = true;
        } else {
            let mut ctx = 0;
            if self.b.avail_u {
                ctx += usize::from(self.f.mi(self.b.mi_row - 1, self.b.mi_col).skip);
            }
            if self.b.avail_l {
                ctx += usize::from(self.f.mi(self.b.mi_row, self.b.mi_col - 1).skip);
            }
            self.b.skip = self.sd.symbol(Mode::F.skip, &mut self.cdf.skip[ctx]) == 1;
        }
    }

    fn read_delta_qindex(&mut self) {
        if self.b.mi_size == self.sb_size() && self.b.skip {
            return;
        }
        if self.read_deltas {
            let mut abs = self.sd.symbol(Mode::F.delta_q, &mut self.cdf.delta_q) as i32;
            if abs == 3 {
                let rem_bits = self.sd.literal(Mode::F.delta_q_rem_bits, 3) + 1;
                let abs_bits = self.sd.literal(Mode::F.delta_q_abs_bits, rem_bits) as i32;
                abs = abs_bits + (1 << rem_bits) + 1;
            }
            if abs != 0 {
                let sign = self.sd.literal(Mode::F.delta_q_sign_bit, 1) == 1;
                let reduced = if sign { -abs } else { abs };
                self.current_q_index =
                    (self.current_q_index + (reduced << self.hdr.delta_q_res)).clamp(1, 255);
            }
        }
    }

    fn read_delta_lf(&mut self) {
        if self.b.mi_size == self.sb_size() && self.b.skip {
            return;
        }
        if self.read_deltas && self.hdr.delta_lf_present {
            let count = if self.hdr.delta_lf_multi {
                if self.num_planes > 1 { 4 } else { 2 }
            } else {
                1
            };
            for i in 0..count {
                let abs = if self.hdr.delta_lf_multi {
                    self.sd
                        .symbol(Mode::F.delta_lf_multi, &mut self.cdf.delta_lf_multi[i])
                        as i32
                } else {
                    self.sd.symbol(Mode::F.delta_lf, &mut self.cdf.delta_lf) as i32
                };
                let abs = if abs == 3 {
                    let n = self.sd.literal(Mode::F.delta_lf_rem_bits, 3) + 1;
                    let bits = self.sd.literal(Mode::F.delta_lf_abs_bits, n) as i32;
                    bits + (1 << n) + 1
                } else {
                    abs
                };
                if abs != 0 {
                    let sign = self.sd.literal(Mode::F.delta_lf_sign_bit, 1) == 1;
                    let reduced = if sign { -abs } else { abs };
                    self.delta_lf[i] = (self.delta_lf[i] + (reduced << self.hdr.delta_lf_res))
                        .clamp(-MAX_LOOP_FILTER, MAX_LOOP_FILTER);
                }
            }
        }
    }

    fn intra_angle_info_y(&mut self) {
        self.b.angle_delta_y = 0;
        if self.b.mi_size >= BLOCK_8X8 && is_directional_mode(self.b.y_mode) {
            let v = self.sd.symbol(
                Mode::F.angle_delta_y,
                &mut self.cdf.angle_delta[usize::from(self.b.y_mode - V_PRED)],
            ) as i32;
            self.b.angle_delta_y = v - 3;
        }
    }

    fn intra_angle_info_uv(&mut self) {
        self.b.angle_delta_uv = 0;
        if self.b.mi_size >= BLOCK_8X8 && is_directional_mode(self.b.uv_mode) {
            let v = self.sd.symbol(
                Mode::F.angle_delta_uv,
                &mut self.cdf.angle_delta[usize::from(self.b.uv_mode - V_PRED)],
            ) as i32;
            self.b.angle_delta_uv = v - 3;
        }
    }

    fn read_cfl_alphas(&mut self) {
        let signs = self.sd.symbol(Mode::F.cfl_sign, &mut self.cdf.cfl_sign) as i32;
        let sign_u = (signs + 1) / 3;
        let sign_v = (signs + 1) % 3;
        self.b.cfl_alpha_u = 0;
        self.b.cfl_alpha_v = 0;
        if sign_u != 0 {
            let ctx = ((sign_u - 1) * 3 + sign_v) as usize;
            let a = 1 + self
                .sd
                .symbol(Mode::F.cfl_alpha_u, &mut self.cdf.cfl_alpha[ctx])
                as i32;
            self.b.cfl_alpha_u = if sign_u == 1 { -a } else { a };
        }
        if sign_v != 0 {
            let ctx = ((sign_v - 1) * 3 + sign_u) as usize;
            let a = 1 + self
                .sd
                .symbol(Mode::F.cfl_alpha_v, &mut self.cdf.cfl_alpha[ctx])
                as i32;
            self.b.cfl_alpha_v = if sign_v == 1 { -a } else { a };
        }
    }

    fn filter_intra_mode_info(&mut self) {
        self.b.use_filter_intra = false;
        if self.seq.tools.enable_filter_intra
            && self.b.y_mode == DC_PRED
            && self.b.palette_size_y == 0
            && block_width(self.b.mi_size).max(block_height(self.b.mi_size)) <= 32
        {
            self.b.use_filter_intra = self.sd.symbol(
                Mode::F.filter_intra,
                &mut self.cdf.filter_intra[usize::from(self.b.mi_size)],
            ) == 1;
            if self.b.use_filter_intra {
                self.b.filter_intra_mode = self
                    .sd
                    .symbol(Mode::F.filter_intra_mode, &mut self.cdf.filter_intra_mode)
                    as u8;
            }
        }
    }

    /// `get_palette_cache`: the above and left blocks' colours, sorted, without repeats.
    fn palette_cache(&self, plane: usize, cache: &mut [u16; 16]) -> usize {
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let above_n = if (r * 4) % 64 != 0 && self.b.avail_u {
            usize::from(self.f.mi(r - 1, c).palette_size[plane])
        } else {
            0
        };
        let left_n = if self.b.avail_l {
            usize::from(self.f.mi(r, c - 1).palette_size[plane])
        } else {
            0
        };
        let stride = self.f.mi_stride;
        let above = if above_n > 0 {
            self.f.palette_colors[(r - 1) * stride + c][plane]
        } else {
            [0; 8]
        };
        let left = if left_n > 0 {
            self.f.palette_colors[r * stride + c - 1][plane]
        } else {
            [0; 8]
        };
        let (mut ai, mut li, mut n) = (0, 0, 0);
        while ai < above_n && li < left_n {
            let (ac, lc) = (above[ai], left[li]);
            if lc < ac {
                if n == 0 || lc != cache[n - 1] {
                    cache[n] = lc;
                    n += 1;
                }
                li += 1;
            } else {
                if n == 0 || ac != cache[n - 1] {
                    cache[n] = ac;
                    n += 1;
                }
                ai += 1;
                if lc == ac {
                    li += 1;
                }
            }
        }
        while ai < above_n {
            let v = above[ai];
            ai += 1;
            if n == 0 || v != cache[n - 1] {
                cache[n] = v;
                n += 1;
            }
        }
        while li < left_n {
            let v = left[li];
            li += 1;
            if n == 0 || v != cache[n - 1] {
                cache[n] = v;
                n += 1;
            }
        }
        n
    }

    fn palette_mode_info(&mut self) {
        let bsize_ctx = usize::from(
            MI_WIDTH_LOG2[usize::from(self.b.mi_size)]
                + MI_HEIGHT_LOG2[usize::from(self.b.mi_size)],
        ) - 2;
        let bd = self.bit_depth;
        let max = (1u32 << bd) - 1;
        if self.b.y_mode == DC_PRED {
            let mut ctx = 0;
            if self.b.avail_u && self.f.mi(self.b.mi_row - 1, self.b.mi_col).palette_size[0] > 0 {
                ctx += 1;
            }
            if self.b.avail_l && self.f.mi(self.b.mi_row, self.b.mi_col - 1).palette_size[0] > 0 {
                ctx += 1;
            }
            if self.sd.symbol(
                Mode::F.palette_y_mode,
                &mut self.cdf.palette_y_mode[bsize_ctx][ctx],
            ) == 1
            {
                let size = self.sd.symbol(
                    Mode::F.palette_y_size,
                    &mut self.cdf.palette_y_size[bsize_ctx],
                ) + 2;
                self.b.palette_size_y = size;
                let mut cache = [0u16; 16];
                let cache_n = self.palette_cache(0, &mut cache);
                let mut colors = [0u16; 8];
                let mut idx = 0;
                let mut i = 0;
                while i < cache_n && idx < size {
                    if self.sd.literal(Mode::F.palette_y_color_from_cache, 1) == 1 {
                        colors[idx] = cache[i];
                        idx += 1;
                    }
                    i += 1;
                }
                if idx < size {
                    colors[idx] = self.sd.literal(Mode::F.palette_y_first_color, bd) as u16;
                    idx += 1;
                }
                let mut palette_bits = 0;
                if idx < size {
                    let min_bits = bd - 3;
                    palette_bits = min_bits + self.sd.literal(Mode::F.palette_y_bits, 2);
                }
                while idx < size {
                    let delta = self.sd.literal(Mode::F.palette_y_delta, palette_bits) + 1;
                    let v = (u32::from(colors[idx - 1]) + delta).min(max);
                    colors[idx] = v as u16;
                    let range = (1u32 << bd) - v - 1;
                    palette_bits = palette_bits.min(ceil_log2(range));
                    idx += 1;
                }
                colors[..size].sort_unstable();
                self.b.palette_colors_y = colors;
            }
        }
        if self.b.has_chroma && self.b.uv_mode == DC_PRED {
            let ctx = usize::from(self.b.palette_size_y > 0);
            if self
                .sd
                .symbol(Mode::F.palette_uv_mode, &mut self.cdf.palette_uv_mode[ctx])
                == 1
            {
                let size = self.sd.symbol(
                    Mode::F.palette_uv_size,
                    &mut self.cdf.palette_uv_size[bsize_ctx],
                ) + 2;
                self.b.palette_size_uv = size;
                let mut cache = [0u16; 16];
                let cache_n = self.palette_cache(1, &mut cache);
                let mut colors = [0u16; 8];
                let mut idx = 0;
                let mut i = 0;
                while i < cache_n && idx < size {
                    if self.sd.literal(Mode::F.palette_u_color_from_cache, 1) == 1 {
                        colors[idx] = cache[i];
                        idx += 1;
                    }
                    i += 1;
                }
                if idx < size {
                    colors[idx] = self.sd.literal(Mode::F.palette_u_first_color, bd) as u16;
                    idx += 1;
                }
                let mut palette_bits = 0;
                if idx < size {
                    let min_bits = bd - 3;
                    palette_bits = min_bits + self.sd.literal(Mode::F.palette_u_bits, 2);
                }
                while idx < size {
                    let delta = self.sd.literal(Mode::F.palette_u_delta, palette_bits);
                    let v = (u32::from(colors[idx - 1]) + delta).min(max);
                    colors[idx] = v as u16;
                    let range = (1u32 << bd) - v;
                    palette_bits = palette_bits.min(ceil_log2(range));
                    idx += 1;
                }
                colors[..size].sort_unstable();
                self.b.palette_colors_u = colors;
                let mut v_colors = [0u16; 8];
                if self.sd.literal(Mode::F.delta_encode_palette_colors_v, 1) == 1 {
                    let min_bits = bd - 4;
                    let max_val = 1i32 << bd;
                    let bits = min_bits + self.sd.literal(Mode::F.palette_v_bits, 2);
                    v_colors[0] = self.sd.literal(Mode::F.palette_v_first_color, bd) as u16;
                    for idx in 1..size {
                        let mut delta = self.sd.literal(Mode::F.palette_v_delta, bits) as i32;
                        if delta != 0 && self.sd.literal(Mode::F.palette_v_sign, 1) == 1 {
                            delta = -delta;
                        }
                        let mut val = i32::from(v_colors[idx - 1]) + delta;
                        if val < 0 {
                            val += max_val;
                        }
                        if val >= max_val {
                            val -= max_val;
                        }
                        v_colors[idx] = val.clamp(0, max as i32) as u16;
                    }
                } else {
                    for c in v_colors.iter_mut().take(size) {
                        *c = self.sd.literal(Mode::F.palette_v_color, bd) as u16;
                    }
                }
                self.b.palette_colors_v = v_colors;
            }
        }
    }

    /// `palette_tokens`: the colour index maps.
    pub fn palette_tokens(&mut self) {
        let block_height_ = block_height(self.b.mi_size);
        let block_width_ = block_width(self.b.mi_size);
        let onscreen_height = block_height_.min((self.f.mi_rows - self.b.mi_row) * 4);
        let onscreen_width = block_width_.min((self.f.mi_cols - self.b.mi_col) * 4);
        if self.b.palette_size_y > 0 {
            self.read_color_map(
                false,
                self.b.palette_size_y,
                block_width_,
                block_height_,
                onscreen_width,
                onscreen_height,
            );
        }
        if self.b.palette_size_uv > 0 {
            let mut bh = block_height_ >> self.sub_y;
            let mut bw = block_width_ >> self.sub_x;
            let mut oh = onscreen_height >> self.sub_y;
            let mut ow = onscreen_width >> self.sub_x;
            if bw < 4 {
                bw += 2;
                ow += 2;
            }
            if bh < 4 {
                bh += 2;
                oh += 2;
            }
            self.read_color_map(true, self.b.palette_size_uv, bw, bh, ow, oh);
        }
    }

    fn read_color_map(&mut self, uv: bool, n: usize, bw: usize, bh: usize, ow: usize, oh: usize) {
        let s = COLOR_MAP_STRIDE;
        let mut map = std::mem::take(if uv {
            &mut self.color_map_uv
        } else {
            &mut self.color_map_y
        });
        map[0] = self.sd.ns(Mode::F.palette_color_index, n as u32) as u8;
        for i in 1..(oh + ow).saturating_sub(1) {
            let hi = i.min(ow - 1);
            let lo = (i + 1).saturating_sub(oh);
            let mut j = hi as isize;
            while j >= lo as isize {
                let (r, c) = (i - j as usize, j as usize);
                // get_palette_color_context
                let mut scores = [0u32; 8];
                let mut order: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
                if c > 0 {
                    scores[usize::from(map[r * s + c - 1])] += 2;
                }
                if r > 0 && c > 0 {
                    scores[usize::from(map[(r - 1) * s + c - 1])] += 1;
                }
                if r > 0 {
                    scores[usize::from(map[(r - 1) * s + c])] += 2;
                }
                for i2 in 0..3 {
                    let mut max_score = scores[i2];
                    let mut max_idx = i2;
                    for (j2, &sc) in scores.iter().enumerate().take(n).skip(i2 + 1) {
                        if sc > max_score {
                            max_score = sc;
                            max_idx = j2;
                        }
                    }
                    if max_idx != i2 {
                        let ms = scores[max_idx];
                        let mo = order[max_idx];
                        let mut k = max_idx;
                        while k > i2 {
                            scores[k] = scores[k - 1];
                            order[k] = order[k - 1];
                            k -= 1;
                        }
                        scores[i2] = ms;
                        order[i2] = mo;
                    }
                }
                let hash: u32 = (0..3)
                    .map(|i| scores[i] * u32::from(PALETTE_COLOR_HASH_MULTIPLIERS[i]))
                    .sum();
                let ctx = PALETTE_COLOR_CONTEXT[(hash as usize).min(8)].max(0) as usize;
                let idx = self.sd.symbol(
                    Mode::F.palette_color_idx,
                    self.cdf.palette_color(uv, n, ctx),
                );
                map[r * s + c] = order[idx.min(7)];
                j -= 1;
            }
        }
        for i in 0..oh {
            for j in ow..bw {
                map[i * s + j] = map[i * s + ow - 1];
            }
        }
        for i in oh..bh {
            for j in 0..bw {
                map[i * s + j] = map[(oh - 1) * s + j];
            }
        }
        if uv {
            self.color_map_uv = map;
        } else {
            self.color_map_y = map;
        }
    }

    pub fn read_block_tx_size(&mut self) {
        let (bw, bh) = (self.b.bw4, self.b.bh4);
        let (r0, c0) = (self.b.mi_row, self.b.mi_col);
        if self.hdr.tx_mode == TX_MODE_SELECT
            && self.b.mi_size > BLOCK_4X4
            && self.b.is_inter
            && !self.b.skip
            && !self.b.lossless
        {
            let max_tx = MAX_TX_SIZE_RECT[usize::from(self.b.mi_size)];
            let tw4 = tx_width(max_tx) / 4;
            let th4 = tx_height(max_tx) / 4;
            let mut row = r0;
            while row < r0 + bh {
                let mut col = c0;
                while col < c0 + bw {
                    self.read_var_tx_size(row, col, max_tx, 0);
                    col += tw4;
                }
                row += th4;
            }
        } else {
            self.read_tx_size(!self.b.skip || !self.b.is_inter);
            let stride = self.f.mi_stride;
            for row in r0..(r0 + bh).min(self.f.mi_alloc_rows) {
                for col in c0..(c0 + bw).min(stride) {
                    self.f.inter_tx_sizes[row * stride + col] = self.b.tx_size;
                }
            }
        }
    }

    fn above_tx_width(&self, row: usize, col: usize) -> usize {
        if row == self.b.mi_row {
            if !self.b.avail_u {
                return 64;
            }
            let m = self.f.mi(row - 1, col);
            if m.skip && m.is_inter {
                return block_width(m.mi_size);
            }
        }
        tx_width(self.f.inter_tx_sizes[(row - 1) * self.f.mi_stride + col])
    }

    fn left_tx_height(&self, row: usize, col: usize) -> usize {
        if col == self.b.mi_col {
            if !self.b.avail_l {
                return 64;
            }
            let m = self.f.mi(row, col - 1);
            if m.skip && m.is_inter {
                return block_height(m.mi_size);
            }
        }
        tx_height(self.f.inter_tx_sizes[row * self.f.mi_stride + col - 1])
    }

    fn read_tx_size(&mut self, allow_select: bool) {
        if self.b.lossless {
            self.b.tx_size = TX_4X4;
            return;
        }
        let max_rect = MAX_TX_SIZE_RECT[usize::from(self.b.mi_size)];
        let max_depth = MAX_TX_DEPTH[usize::from(self.b.mi_size)];
        self.b.tx_size = max_rect;
        if self.b.mi_size > BLOCK_4X4 && allow_select && self.hdr.tx_mode == TX_MODE_SELECT {
            let max_w = tx_width(max_rect);
            let max_h = tx_height(max_rect);
            let (r, c) = (self.b.mi_row, self.b.mi_col);
            let above_w = if self.b.avail_u && self.f.mi(r - 1, c).is_inter {
                block_width(self.f.mi(r - 1, c).mi_size)
            } else if self.b.avail_u {
                self.above_tx_width(r, c)
            } else {
                0
            };
            let left_h = if self.b.avail_l && self.f.mi(r, c - 1).is_inter {
                block_height(self.f.mi(r, c - 1).mi_size)
            } else if self.b.avail_l {
                self.left_tx_height(r, c)
            } else {
                0
            };
            let ctx = usize::from(above_w >= max_w) + usize::from(left_h >= max_h);
            let depth = match max_depth {
                4 => self
                    .sd
                    .symbol(Mode::F.tx_64x64, &mut self.cdf.tx_64x64[ctx]),
                3 => self
                    .sd
                    .symbol(Mode::F.tx_32x32, &mut self.cdf.tx_32x32[ctx]),
                2 => self
                    .sd
                    .symbol(Mode::F.tx_16x16, &mut self.cdf.tx_16x16[ctx]),
                _ => self.sd.symbol(Mode::F.tx_8x8, &mut self.cdf.tx_8x8[ctx]),
            };
            for _ in 0..depth {
                self.b.tx_size = SPLIT_TX_SIZE[usize::from(self.b.tx_size)];
            }
        }
    }

    fn read_var_tx_size(&mut self, row: usize, col: usize, tx_sz: u8, depth: usize) {
        if row >= self.f.mi_rows || col >= self.f.mi_cols {
            return;
        }
        let split = if tx_sz == TX_4X4 || depth == 2 {
            false
        } else {
            let above = self.above_tx_width(row, col) < tx_width(tx_sz);
            let left = self.left_tx_height(row, col) < tx_height(tx_sz);
            let size = 64.min(block_width(self.b.mi_size).max(block_height(self.b.mi_size)));
            let max_tx = find_tx_size(size, size);
            let sqr_up = TX_SIZE_SQR_UP[usize::from(tx_sz)];
            let ctx = usize::from(sqr_up != max_tx) * 3
                + (4 - usize::from(max_tx)) * 6
                + usize::from(above)
                + usize::from(left);
            self.sd
                .symbol(Mode::F.txfm_split, &mut self.cdf.txfm_split[ctx.min(20)])
                == 1
        };
        let w4 = tx_width(tx_sz) / 4;
        let h4 = tx_height(tx_sz) / 4;
        if split {
            let sub = SPLIT_TX_SIZE[usize::from(tx_sz)];
            let step_w = tx_width(sub) / 4;
            let step_h = tx_height(sub) / 4;
            let mut i = 0;
            while i < h4 {
                let mut j = 0;
                while j < w4 {
                    self.read_var_tx_size(row + i, col + j, sub, depth + 1);
                    j += step_w;
                }
                i += step_h;
            }
        } else {
            let stride = self.f.mi_stride;
            for i in 0..h4 {
                for j in 0..w4 {
                    if row + i < self.f.mi_alloc_rows && col + j < stride {
                        self.f.inter_tx_sizes[(row + i) * stride + col + j] = tx_sz;
                    }
                }
            }
            self.b.tx_size = tx_sz;
        }
    }

    fn inter_frame_mode_info(&mut self) -> Result<(), Av1Error> {
        self.b.use_intrabc = false;
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let left = if self.b.avail_l {
            self.f.mi(r, c - 1).ref_frame
        } else {
            [INTRA_FRAME, NONE]
        };
        let above = if self.b.avail_u {
            self.f.mi(r - 1, c).ref_frame
        } else {
            [INTRA_FRAME, NONE]
        };
        self.b.left_ref_frame = left;
        self.b.above_ref_frame = above;
        self.b.left_intra = left[0] <= INTRA_FRAME;
        self.b.above_intra = above[0] <= INTRA_FRAME;
        self.b.left_single = left[1] <= INTRA_FRAME;
        self.b.above_single = above[1] <= INTRA_FRAME;
        self.b.skip = false;
        self.inter_segment_id(true);
        self.read_skip_mode();
        if self.b.skip_mode {
            self.b.skip = true;
        } else {
            self.read_skip();
        }
        if !self.hdr.seg_id_pre_skip {
            self.inter_segment_id(false);
        }
        self.b.lossless = self.hdr.lossless_array[self.b.segment_id];
        self.read_cdef();
        self.read_delta_qindex();
        self.read_delta_lf();
        self.read_deltas = false;
        self.read_is_inter();
        if self.b.is_inter {
            self.inter_block_mode_info()
        } else {
            self.intra_block_mode_info();
            Ok(())
        }
    }

    fn inter_segment_id(&mut self, pre_skip: bool) {
        if !self.hdr.segmentation_enabled {
            self.b.segment_id = 0;
            return;
        }
        let predicted = self.get_segment_id();
        if self.hdr.segmentation_update_map {
            if pre_skip && !self.hdr.seg_id_pre_skip {
                self.b.segment_id = 0;
                return;
            }
            if !pre_skip && self.b.skip {
                self.set_seg_pred_ctx(0);
                self.read_segment_id();
                return;
            }
            if self.hdr.segmentation_temporal_update {
                let ctx = usize::from(self.left_seg_pred_ctx[self.b.mi_row])
                    + usize::from(self.above_seg_pred_ctx[self.b.mi_col]);
                let pred = self.sd.symbol(
                    Mode::F.segment_id_predicted,
                    &mut self.cdf.segment_id_predicted[ctx.min(2)],
                ) as u8;
                if pred == 1 {
                    self.b.segment_id = predicted;
                } else {
                    self.read_segment_id();
                }
                self.set_seg_pred_ctx(pred);
            } else {
                self.read_segment_id();
            }
        } else {
            self.b.segment_id = predicted;
        }
    }

    fn set_seg_pred_ctx(&mut self, v: u8) {
        for i in 0..self.b.bw4 {
            if let Some(x) = self.above_seg_pred_ctx.get_mut(self.b.mi_col + i) {
                *x = v;
            }
        }
        for i in 0..self.b.bh4 {
            if let Some(x) = self.left_seg_pred_ctx.get_mut(self.b.mi_row + i) {
                *x = v;
            }
        }
    }

    fn get_segment_id(&self) -> usize {
        let x_mis = (self.f.mi_cols - self.b.mi_col).min(self.b.bw4);
        let y_mis = (self.f.mi_rows - self.b.mi_row).min(self.b.bh4);
        let mut seg = 7u8;
        for y in 0..y_mis {
            for x in 0..x_mis {
                seg = seg.min(
                    self.f.prev_segment_ids
                        [(self.b.mi_row + y) * self.f.mi_stride + self.b.mi_col + x],
                );
            }
        }
        usize::from(seg)
    }

    fn read_is_inter(&mut self) {
        let sid = self.b.segment_id;
        self.b.is_inter = if self.b.skip_mode {
            true
        } else if self.hdr.seg_feature_active(sid, SEG_LVL_REF_FRAME) {
            self.hdr.seg.data[sid][SEG_LVL_REF_FRAME] != i32::from(INTRA_FRAME)
        } else if self.hdr.seg_feature_active(sid, SEG_LVL_GLOBALMV) {
            true
        } else {
            let b = &self.b;
            let ctx = if b.avail_u && b.avail_l {
                if b.left_intra && b.above_intra {
                    3
                } else {
                    usize::from(b.left_intra || b.above_intra)
                }
            } else if b.avail_u || b.avail_l {
                2 * usize::from(if b.avail_u {
                    b.above_intra
                } else {
                    b.left_intra
                })
            } else {
                0
            };
            self.sd
                .symbol(Mode::F.is_inter, &mut self.cdf.is_inter[ctx])
                == 1
        };
    }

    fn intra_block_mode_info(&mut self) {
        self.b.ref_frame = [INTRA_FRAME, NONE];
        self.reset_inter_fields();
        let ctx = usize::from(SIZE_GROUP[usize::from(self.b.mi_size)]);
        self.b.y_mode = self.sd.symbol(Mode::F.y_mode, &mut self.cdf.y_mode[ctx]) as u8;
        self.intra_mode_info_rest();
    }

    fn count_refs(&self, frame_type: i8) -> usize {
        let b = &self.b;
        let mut c = 0;
        if b.avail_u {
            c += usize::from(b.above_ref_frame[0] == frame_type)
                + usize::from(b.above_ref_frame[1] == frame_type);
        }
        if b.avail_l {
            c += usize::from(b.left_ref_frame[0] == frame_type)
                + usize::from(b.left_ref_frame[1] == frame_type);
        }
        c
    }

    fn ctx_comp_ref(&self) -> usize {
        ref_count_ctx(
            self.count_refs(LAST_FRAME) + self.count_refs(LAST2_FRAME),
            self.count_refs(LAST3_FRAME) + self.count_refs(GOLDEN_FRAME),
        )
    }

    fn ctx_comp_ref_p1(&self) -> usize {
        ref_count_ctx(self.count_refs(LAST_FRAME), self.count_refs(LAST2_FRAME))
    }

    fn ctx_comp_ref_p2(&self) -> usize {
        ref_count_ctx(self.count_refs(LAST3_FRAME), self.count_refs(GOLDEN_FRAME))
    }

    fn ctx_comp_bwdref(&self) -> usize {
        ref_count_ctx(
            self.count_refs(BWDREF_FRAME) + self.count_refs(ALTREF2_FRAME),
            self.count_refs(ALTREF_FRAME),
        )
    }

    fn ctx_comp_bwdref_p1(&self) -> usize {
        ref_count_ctx(
            self.count_refs(BWDREF_FRAME),
            self.count_refs(ALTREF2_FRAME),
        )
    }

    fn ctx_single_ref_p1(&self) -> usize {
        let fwd = self.count_refs(LAST_FRAME)
            + self.count_refs(LAST2_FRAME)
            + self.count_refs(LAST3_FRAME)
            + self.count_refs(GOLDEN_FRAME);
        let bwd = self.count_refs(BWDREF_FRAME)
            + self.count_refs(ALTREF2_FRAME)
            + self.count_refs(ALTREF_FRAME);
        ref_count_ctx(fwd, bwd)
    }

    fn ctx_comp_mode(&self) -> usize {
        let b = &self.b;
        if b.avail_u && b.avail_l {
            if b.above_single && b.left_single {
                usize::from(
                    check_backward(b.above_ref_frame[0]) ^ check_backward(b.left_ref_frame[0]),
                )
            } else if b.above_single {
                2 + usize::from(check_backward(b.above_ref_frame[0]) || b.above_intra)
            } else if b.left_single {
                2 + usize::from(check_backward(b.left_ref_frame[0]) || b.left_intra)
            } else {
                4
            }
        } else if b.avail_u {
            if b.above_single {
                usize::from(check_backward(b.above_ref_frame[0]))
            } else {
                3
            }
        } else if b.avail_l {
            if b.left_single {
                usize::from(check_backward(b.left_ref_frame[0]))
            } else {
                3
            }
        } else {
            1
        }
    }

    fn ctx_comp_ref_type(&self) -> usize {
        let b = &self.b;
        let samedir = |a: i8, c: i8| (a >= BWDREF_FRAME) == (c >= BWDREF_FRAME);
        let (above0, above1) = (b.above_ref_frame[0], b.above_ref_frame[1]);
        let (left0, left1) = (b.left_ref_frame[0], b.left_ref_frame[1]);
        let above_comp_inter = b.avail_u && !b.above_intra && !b.above_single;
        let left_comp_inter = b.avail_l && !b.left_intra && !b.left_single;
        let above_uni_comp = above_comp_inter && samedir(above0, above1);
        let left_uni_comp = left_comp_inter && samedir(left0, left1);
        if b.avail_u && !b.above_intra && b.avail_l && !b.left_intra {
            let same = usize::from(samedir(above0, left0));
            if !above_comp_inter && !left_comp_inter {
                1 + 2 * same
            } else if !above_comp_inter {
                if !left_uni_comp { 1 } else { 3 + same }
            } else if !left_comp_inter {
                if !above_uni_comp { 1 } else { 3 + same }
            } else if !above_uni_comp && !left_uni_comp {
                0
            } else if !above_uni_comp || !left_uni_comp {
                2
            } else {
                3 + usize::from((above0 == BWDREF_FRAME) == (left0 == BWDREF_FRAME))
            }
        } else if b.avail_u && b.avail_l {
            if above_comp_inter {
                1 + 2 * usize::from(above_uni_comp)
            } else if left_comp_inter {
                1 + 2 * usize::from(left_uni_comp)
            } else {
                2
            }
        } else if above_comp_inter {
            4 * usize::from(above_uni_comp)
        } else if left_comp_inter {
            4 * usize::from(left_uni_comp)
        } else {
            2
        }
    }

    fn read_ref_frames(&mut self) {
        let sid = self.b.segment_id;
        if self.b.skip_mode {
            self.b.ref_frame = self.hdr.skip_mode_frame;
            return;
        }
        if self.hdr.seg_feature_active(sid, SEG_LVL_REF_FRAME) {
            self.b.ref_frame = [
                self.hdr.seg.data[sid][SEG_LVL_REF_FRAME].clamp(0, 7) as i8,
                NONE,
            ];
            return;
        }
        if self.hdr.seg_feature_active(sid, SEG_LVL_SKIP)
            || self.hdr.seg_feature_active(sid, SEG_LVL_GLOBALMV)
        {
            self.b.ref_frame = [LAST_FRAME, NONE];
            return;
        }
        let comp = if self.hdr.reference_select && self.b.bw4.min(self.b.bh4) >= 2 {
            let ctx = self.ctx_comp_mode();
            self.sd
                .symbol(Mode::F.comp_mode, &mut self.cdf.comp_mode[ctx])
                == 1
        } else {
            false
        };
        if comp {
            let ctx = self.ctx_comp_ref_type();
            let bidir = self
                .sd
                .symbol(Mode::F.comp_ref_type, &mut self.cdf.comp_ref_type[ctx])
                == 1;
            if !bidir {
                let ctx = self.ctx_single_ref_p1();
                if self
                    .sd
                    .symbol(Mode::F.uni_comp_ref, &mut self.cdf.uni_comp_ref[ctx][0])
                    == 1
                {
                    self.b.ref_frame = [BWDREF_FRAME, ALTREF_FRAME];
                } else {
                    let ctx1 = ref_count_ctx(
                        self.count_refs(LAST2_FRAME),
                        self.count_refs(LAST3_FRAME) + self.count_refs(GOLDEN_FRAME),
                    );
                    if self
                        .sd
                        .symbol(Mode::F.uni_comp_ref, &mut self.cdf.uni_comp_ref[ctx1][1])
                        == 1
                    {
                        let ctx2 = self.ctx_comp_ref_p2();
                        if self
                            .sd
                            .symbol(Mode::F.uni_comp_ref, &mut self.cdf.uni_comp_ref[ctx2][2])
                            == 1
                        {
                            self.b.ref_frame = [LAST_FRAME, GOLDEN_FRAME];
                        } else {
                            self.b.ref_frame = [LAST_FRAME, LAST3_FRAME];
                        }
                    } else {
                        self.b.ref_frame = [LAST_FRAME, LAST2_FRAME];
                    }
                }
            } else {
                let ctx = self.ctx_comp_ref();
                if self
                    .sd
                    .symbol(Mode::F.comp_ref, &mut self.cdf.comp_ref[ctx][0])
                    == 0
                {
                    let ctx = self.ctx_comp_ref_p1();
                    self.b.ref_frame[0] = if self
                        .sd
                        .symbol(Mode::F.comp_ref, &mut self.cdf.comp_ref[ctx][1])
                        == 1
                    {
                        LAST2_FRAME
                    } else {
                        LAST_FRAME
                    };
                } else {
                    let ctx = self.ctx_comp_ref_p2();
                    self.b.ref_frame[0] = if self
                        .sd
                        .symbol(Mode::F.comp_ref, &mut self.cdf.comp_ref[ctx][2])
                        == 1
                    {
                        GOLDEN_FRAME
                    } else {
                        LAST3_FRAME
                    };
                }
                let ctx = self.ctx_comp_bwdref();
                if self
                    .sd
                    .symbol(Mode::F.comp_bwd_ref, &mut self.cdf.comp_bwd_ref[ctx][0])
                    == 0
                {
                    let ctx = self.ctx_comp_bwdref_p1();
                    self.b.ref_frame[1] = if self
                        .sd
                        .symbol(Mode::F.comp_bwd_ref, &mut self.cdf.comp_bwd_ref[ctx][1])
                        == 1
                    {
                        ALTREF2_FRAME
                    } else {
                        BWDREF_FRAME
                    };
                } else {
                    self.b.ref_frame[1] = ALTREF_FRAME;
                }
            }
        } else {
            let ctx = self.ctx_single_ref_p1();
            if self
                .sd
                .symbol(Mode::F.single_ref, &mut self.cdf.single_ref[ctx][0])
                == 1
            {
                let ctx = self.ctx_comp_bwdref();
                if self
                    .sd
                    .symbol(Mode::F.single_ref, &mut self.cdf.single_ref[ctx][1])
                    == 0
                {
                    let ctx = self.ctx_comp_bwdref_p1();
                    self.b.ref_frame[0] = if self
                        .sd
                        .symbol(Mode::F.single_ref, &mut self.cdf.single_ref[ctx][5])
                        == 1
                    {
                        ALTREF2_FRAME
                    } else {
                        BWDREF_FRAME
                    };
                } else {
                    self.b.ref_frame[0] = ALTREF_FRAME;
                }
            } else {
                let ctx = self.ctx_comp_ref();
                if self
                    .sd
                    .symbol(Mode::F.single_ref, &mut self.cdf.single_ref[ctx][2])
                    == 1
                {
                    let ctx = self.ctx_comp_ref_p2();
                    self.b.ref_frame[0] = if self
                        .sd
                        .symbol(Mode::F.single_ref, &mut self.cdf.single_ref[ctx][4])
                        == 1
                    {
                        GOLDEN_FRAME
                    } else {
                        LAST3_FRAME
                    };
                } else {
                    let ctx = self.ctx_comp_ref_p1();
                    self.b.ref_frame[0] = if self
                        .sd
                        .symbol(Mode::F.single_ref, &mut self.cdf.single_ref[ctx][3])
                        == 1
                    {
                        LAST2_FRAME
                    } else {
                        LAST_FRAME
                    };
                }
            }
            self.b.ref_frame[1] = NONE;
        }
    }

    fn inter_block_mode_info(&mut self) -> Result<(), Av1Error> {
        self.b.palette_size_y = 0;
        self.b.palette_size_uv = 0;
        self.b.use_filter_intra = false;
        self.b.angle_delta_y = 0;
        self.b.angle_delta_uv = 0;
        self.b.uv_mode = DC_PRED;
        self.read_ref_frames();
        let is_compound = self.b.ref_frame[1] > INTRA_FRAME;
        self.find_mv_stack(is_compound);
        let sid = self.b.segment_id;
        if self.b.skip_mode {
            self.b.y_mode = NEAREST_NEARESTMV;
        } else if self.hdr.seg_feature_active(sid, SEG_LVL_SKIP)
            || self.hdr.seg_feature_active(sid, SEG_LVL_GLOBALMV)
        {
            self.b.y_mode = GLOBALMV;
        } else if is_compound {
            let ctx = usize::from(
                COMPOUND_MODE_CTX_MAP[self.b.ref_mv_context >> 1][self.b.new_mv_context.min(4)],
            );
            self.b.y_mode = NEAREST_NEARESTMV
                + self
                    .sd
                    .symbol(Mode::F.compound_mode, &mut self.cdf.compound_mode[ctx])
                    as u8;
        } else {
            let ctx = self.b.new_mv_context;
            if self
                .sd
                .symbol(Mode::F.new_mv, &mut self.cdf.new_mv[ctx.min(5)])
                == 0
            {
                self.b.y_mode = NEWMV;
            } else {
                let ctx = self.b.zero_mv_context;
                if self
                    .sd
                    .symbol(Mode::F.zero_mv, &mut self.cdf.zero_mv[ctx.min(1)])
                    == 0
                {
                    self.b.y_mode = GLOBALMV;
                } else {
                    let ctx = self.b.ref_mv_context;
                    self.b.y_mode = if self
                        .sd
                        .symbol(Mode::F.ref_mv, &mut self.cdf.ref_mv[ctx.min(5)])
                        == 0
                    {
                        NEARESTMV
                    } else {
                        NEARMV
                    };
                }
            }
        }
        self.b.ref_mv_idx = 0;
        let y = self.b.y_mode;
        if y == NEWMV || y == NEW_NEWMV {
            for idx in 0..2 {
                if self.b.num_mv_found > idx + 1 {
                    let ctx = self.b.drl_ctx_stack[idx];
                    let drl = self
                        .sd
                        .symbol(Mode::F.drl_mode, &mut self.cdf.drl_mode[ctx]);
                    if drl == 0 {
                        self.b.ref_mv_idx = idx;
                        break;
                    }
                    self.b.ref_mv_idx = idx + 1;
                }
            }
        } else if matches!(y, NEARMV | NEAR_NEARMV | NEAR_NEWMV | NEW_NEARMV) {
            self.b.ref_mv_idx = 1;
            for idx in 1..3 {
                if self.b.num_mv_found > idx + 1 {
                    let ctx = self.b.drl_ctx_stack[idx];
                    let drl = self
                        .sd
                        .symbol(Mode::F.drl_mode, &mut self.cdf.drl_mode[ctx]);
                    if drl == 0 {
                        self.b.ref_mv_idx = idx;
                        break;
                    }
                    self.b.ref_mv_idx = idx + 1;
                }
            }
        }
        self.assign_mv(is_compound)?;
        self.read_interintra_mode(is_compound);
        self.read_motion_mode(is_compound);
        self.read_compound_type(is_compound);
        if self.hdr.interpolation_filter == SWITCHABLE {
            let dirs = if self.seq.tools.enable_dual_filter {
                2
            } else {
                1
            };
            for dir in 0..dirs {
                if self.needs_interp_filter() {
                    let ctx = self.interp_filter_ctx(dir);
                    self.b.interp_filter[dir] = self
                        .sd
                        .symbol(Mode::F.interp_filter, &mut self.cdf.interp_filter[ctx])
                        as u8;
                } else {
                    self.b.interp_filter[dir] = EIGHTTAP;
                }
            }
            if !self.seq.tools.enable_dual_filter {
                self.b.interp_filter[1] = self.b.interp_filter[0];
            }
        } else {
            self.b.interp_filter = [self.hdr.interpolation_filter; 2];
        }
        Ok(())
    }

    fn interp_filter_ctx(&self, dir: usize) -> usize {
        let b = &self.b;
        let mut ctx = ((dir & 1) * 2 + usize::from(b.ref_frame[1] > INTRA_FRAME)) * 4;
        let mut left_type = 3;
        let mut above_type = 3;
        if b.avail_l {
            let m = self.f.mi(b.mi_row, b.mi_col - 1);
            if m.ref_frame[0] == b.ref_frame[0] || m.ref_frame[1] == b.ref_frame[0] {
                left_type = usize::from(m.interp_filter[dir]);
            }
        }
        if b.avail_u {
            let m = self.f.mi(b.mi_row - 1, b.mi_col);
            if m.ref_frame[0] == b.ref_frame[0] || m.ref_frame[1] == b.ref_frame[0] {
                above_type = usize::from(m.interp_filter[dir]);
            }
        }
        if left_type == above_type {
            ctx += left_type;
        } else if left_type == 3 {
            ctx += above_type;
        } else if above_type == 3 {
            ctx += left_type;
        } else {
            ctx += 3;
        }
        ctx.min(15)
    }

    fn needs_interp_filter(&self) -> bool {
        let b = &self.b;
        let large = block_width(b.mi_size).min(block_height(b.mi_size)) >= 8;
        if b.skip_mode || b.motion_mode == LOCALWARP {
            false
        } else if large && b.y_mode == GLOBALMV {
            self.hdr.gm_type[b.ref_frame[0] as usize] == TRANSLATION
        } else if large && b.y_mode == GLOBAL_GLOBALMV {
            self.hdr.gm_type[b.ref_frame[0] as usize] == TRANSLATION
                || self.hdr.gm_type[b.ref_frame[1].max(0) as usize] == TRANSLATION
        } else {
            true
        }
    }

    fn get_mode(&self, ref_list: usize) -> u8 {
        let y = self.b.y_mode;
        if ref_list == 0 {
            if y < NEAREST_NEARESTMV {
                y
            } else if matches!(y, NEW_NEWMV | NEW_NEARESTMV | NEW_NEARMV) {
                NEWMV
            } else if matches!(y, NEAREST_NEARESTMV | NEAREST_NEWMV) {
                NEARESTMV
            } else if matches!(y, NEAR_NEARMV | NEAR_NEWMV) {
                NEARMV
            } else {
                GLOBALMV
            }
        } else if matches!(y, NEW_NEWMV | NEAREST_NEWMV | NEAR_NEWMV) {
            NEWMV
        } else if matches!(y, NEAREST_NEARESTMV | NEW_NEARESTMV) {
            NEARESTMV
        } else if matches!(y, NEAR_NEARMV | NEW_NEARMV) {
            NEARMV
        } else {
            GLOBALMV
        }
    }

    fn assign_mv(&mut self, is_compound: bool) -> Result<(), Av1Error> {
        for i in 0..1 + usize::from(is_compound) {
            let comp_mode = if self.b.use_intrabc {
                NEWMV
            } else {
                self.get_mode(i)
            };
            if self.b.use_intrabc {
                self.b.pred_mv[0] = self.b.ref_stack_mv[0][0];
                if self.b.pred_mv[0] == [0, 0] {
                    self.b.pred_mv[0] = self.b.ref_stack_mv[1][0];
                }
                if self.b.pred_mv[0] == [0, 0] {
                    let sb4 = bh4(self.sb_size()) as i32;
                    if (self.b.mi_row as i32) - sb4 < self.t.row_start as i32 {
                        self.b.pred_mv[0] = [0, -(sb4 * 4 + INTRABC_DELAY_PIXELS) * 8];
                    } else {
                        self.b.pred_mv[0] = [-(sb4 * 4 * 8), 0];
                    }
                }
            } else if comp_mode == GLOBALMV {
                self.b.pred_mv[i] = self.b.global_mvs[i];
            } else {
                let mut pos = if comp_mode == NEARESTMV {
                    0
                } else {
                    self.b.ref_mv_idx
                };
                if comp_mode == NEWMV && self.b.num_mv_found <= 1 {
                    pos = 0;
                }
                self.b.pred_mv[i] = self.b.ref_stack_mv[pos.min(MAX_REF_MV_STACK_SIZE)][i];
            }
            if comp_mode == NEWMV {
                self.read_mv(i);
            } else {
                self.b.mv[i] = self.b.pred_mv[i];
            }
        }
        // is_mv_valid: what the prediction can be trusted with
        for i in 0..1 + usize::from(is_compound) {
            if self.b.mv[i][0].abs() >= 1 << 14 || self.b.mv[i][1].abs() >= 1 << 14 {
                return Err(Av1Error::Corrupt("a motion vector is out of range"));
            }
        }
        if self.b.use_intrabc && !self.intrabc_mv_valid() {
            return Err(Av1Error::Corrupt(
                "an intra block copy reads from a part of the frame not yet decoded",
            ));
        }
        Ok(())
    }

    /// The intra block copy half of `is_mv_valid`: the source must be decoded and in this tile.
    fn intrabc_mv_valid(&self) -> bool {
        let b = &self.b;
        let bw = block_width(b.mi_size) as i32;
        let bh = block_height(b.mi_size) as i32;
        let mv = b.mv[0];
        if mv[0] & 7 != 0 || mv[1] & 7 != 0 {
            return false;
        }
        let delta_row = mv[0] >> 3;
        let delta_col = mv[1] >> 3;
        let mut src_top = b.mi_row as i32 * 4 + delta_row;
        let mut src_left = b.mi_col as i32 * 4 + delta_col;
        let src_bottom = src_top + bh;
        let src_right = src_left + bw;
        if b.has_chroma {
            if bw < 8 && self.sub_x == 1 {
                src_left -= 4;
            }
            if bh < 8 && self.sub_y == 1 {
                src_top -= 4;
            }
        }
        let t = &self.t;
        if src_top < t.row_start as i32 * 4
            || src_left < t.col_start as i32 * 4
            || src_bottom > t.row_end as i32 * 4
            || src_right > t.col_end as i32 * 4
        {
            return false;
        }
        let sb_h = block_height(self.sb_size()) as i32;
        let active_sb_row = (b.mi_row as i32 * 4) / sb_h;
        let active_sb64_col = (b.mi_col as i32 * 4) >> 6;
        let src_sb_row = (src_bottom - 1) / sb_h;
        let src_sb64_col = (src_right - 1) >> 6;
        let total_sb64_per_row = ((t.col_end as i32 - t.col_start as i32 - 1) >> 4) + 1;
        let active_sb64 = active_sb_row * total_sb64_per_row + active_sb64_col;
        let src_sb64 = src_sb_row * total_sb64_per_row + src_sb64_col;
        if src_sb64 >= active_sb64 - 4 {
            return false;
        }
        let gradient = 1 + 4 + i32::from(self.seq.tools.use_128x128_superblock);
        let wf_offset = gradient * (active_sb_row - src_sb_row);
        !(src_sb_row > active_sb_row || src_sb64_col >= active_sb64_col - 4 + wf_offset)
    }

    fn read_mv(&mut self, r: usize) {
        let mv_ctx = usize::from(self.b.use_intrabc);
        let joint = self
            .sd
            .symbol(Mode::F.mv_joint, &mut self.cdf.mv_joint[mv_ctx]);
        let mut diff = [0, 0];
        if joint == 2 || joint == 3 {
            diff[0] = self.read_mv_component(mv_ctx, 0);
        }
        if joint == 1 || joint == 3 {
            diff[1] = self.read_mv_component(mv_ctx, 1);
        }
        self.b.mv[r] = [
            self.b.pred_mv[r][0] + diff[0],
            self.b.pred_mv[r][1] + diff[1],
        ];
    }

    fn read_mv_component(&mut self, ctx: usize, comp: usize) -> i32 {
        let sign = self
            .sd
            .symbol(Mode::F.mv_sign, &mut self.cdf.mv_sign[ctx][comp])
            == 1;
        let class = self
            .sd
            .symbol(Mode::F.mv_class, &mut self.cdf.mv_class[ctx][comp]);

        let mag = if class == 0 {
            let bit = self.sd.symbol(
                Mode::F.mv_class0_bit,
                &mut self.cdf.mv_class0_bit[ctx][comp],
            );
            let fr = if self.hdr.force_integer_mv {
                3
            } else {
                self.sd.symbol(
                    Mode::F.mv_class0_fr,
                    &mut self.cdf.mv_class0_fr[ctx][comp][bit],
                )
            };
            let hp = if self.hdr.allow_high_precision_mv {
                self.sd
                    .symbol(Mode::F.mv_class0_hp, &mut self.cdf.mv_class0_hp[ctx][comp])
            } else {
                1
            };
            ((bit << 3) | (fr << 1) | hp) as i32 + 1
        } else {
            let mut d = 0usize;
            for i in 0..class.min(10) {
                let bit = self
                    .sd
                    .symbol(Mode::F.mv_bit, &mut self.cdf.mv_bit[ctx][comp][i]);
                d |= bit << i;
            }
            let base = 2i32 << (class + 2);
            let fr = if self.hdr.force_integer_mv {
                3
            } else {
                self.sd
                    .symbol(Mode::F.mv_fr, &mut self.cdf.mv_fr[ctx][comp])
            };
            let hp = if self.hdr.allow_high_precision_mv {
                self.sd
                    .symbol(Mode::F.mv_hp, &mut self.cdf.mv_hp[ctx][comp])
            } else {
                1
            };
            base + ((d << 3) | (fr << 1) | hp) as i32 + 1
        };
        if sign { -mag } else { mag }
    }

    fn read_interintra_mode(&mut self, is_compound: bool) {
        self.b.interintra = false;
        if !self.b.skip_mode
            && self.seq.tools.enable_interintra_compound
            && !is_compound
            && self.b.mi_size >= BLOCK_8X8
            && self.b.mi_size <= BLOCK_32X32
        {
            let ctx = usize::from(SIZE_GROUP[usize::from(self.b.mi_size)]) - 1;
            self.b.interintra = self
                .sd
                .symbol(Mode::F.inter_intra, &mut self.cdf.inter_intra[ctx])
                == 1;
            if self.b.interintra {
                self.b.interintra_mode = self.sd.symbol(
                    Mode::F.inter_intra_mode,
                    &mut self.cdf.inter_intra_mode[ctx],
                ) as u8;
                self.b.ref_frame[1] = INTRA_FRAME;
                self.b.angle_delta_y = 0;
                self.b.angle_delta_uv = 0;
                self.b.use_filter_intra = false;
                self.b.wedge_interintra = self.sd.symbol(
                    Mode::F.wedge_inter_intra,
                    &mut self.cdf.wedge_inter_intra[usize::from(self.b.mi_size)],
                ) == 1;
                if self.b.wedge_interintra {
                    self.b.wedge_index = self.sd.symbol(
                        Mode::F.wedge_index,
                        &mut self.cdf.wedge_index[usize::from(self.b.mi_size)],
                    );
                    self.b.wedge_sign = 0;
                }
            }
        }
    }

    fn read_motion_mode(&mut self, is_compound: bool) {
        self.b.motion_mode = SIMPLE;
        if self.b.skip_mode || !self.hdr.is_motion_mode_switchable {
            return;
        }
        if block_width(self.b.mi_size).min(block_height(self.b.mi_size)) < 8 {
            return;
        }
        if !self.hdr.force_integer_mv
            && (self.b.y_mode == GLOBALMV || self.b.y_mode == GLOBAL_GLOBALMV)
            && self.hdr.gm_type[self.b.ref_frame[0] as usize] > TRANSLATION
        {
            return;
        }
        if is_compound || self.b.ref_frame[1] == INTRA_FRAME || !self.has_overlappable_candidates()
        {
            return;
        }
        self.find_warp_samples();
        if self.hdr.force_integer_mv
            || self.b.num_samples == 0
            || !self.hdr.allow_warped_motion
            || self.is_scaled(self.b.ref_frame[0])
        {
            let use_obmc = self.sd.symbol(
                Mode::F.use_obmc,
                &mut self.cdf.use_obmc[usize::from(self.b.mi_size)],
            ) == 1;
            self.b.motion_mode = if use_obmc { OBMC } else { SIMPLE };
        } else {
            self.b.motion_mode = self.sd.symbol(
                Mode::F.motion_mode,
                &mut self.cdf.motion_mode[usize::from(self.b.mi_size)],
            ) as u8;
        }
    }

    /// `is_scaled`: whether a reference frame differs in size from this frame.
    pub fn is_scaled(&self, ref_frame: i8) -> bool {
        let idx = self.hdr.ref_frame_idx[(ref_frame - LAST_FRAME).clamp(0, 6) as usize];
        let slot = &self.refs[idx];
        let fw = self.hdr.frame_width as i64;
        let fh = self.hdr.frame_height as i64;
        let x_scale = ((i64::from(slot.upscaled_width) << 14) + fw / 2) / fw;
        let y_scale = ((i64::from(slot.frame_height) << 14) + fh / 2) / fh;
        x_scale != 1 << 14 || y_scale != 1 << 14
    }

    fn read_compound_type(&mut self, is_compound: bool) {
        self.b.comp_group_idx = 0;
        self.b.compound_idx = 1;
        if self.b.skip_mode {
            self.b.compound_type = COMPOUND_AVERAGE;
            return;
        }
        if is_compound {
            let n = WEDGE_BITS[usize::from(self.b.mi_size)];
            if self.seq.tools.enable_masked_compound {
                let ctx = self.comp_group_idx_ctx();
                self.b.comp_group_idx = self
                    .sd
                    .symbol(Mode::F.comp_group_idx, &mut self.cdf.comp_group_idx[ctx])
                    as u8;
            }
            if self.b.comp_group_idx == 0 {
                if self.seq.tools.enable_jnt_comp {
                    let ctx = self.compound_idx_ctx();
                    self.b.compound_idx = self
                        .sd
                        .symbol(Mode::F.compound_idx, &mut self.cdf.compound_idx[ctx])
                        as u8;
                    self.b.compound_type = if self.b.compound_idx == 1 {
                        COMPOUND_AVERAGE
                    } else {
                        COMPOUND_DISTANCE
                    };
                } else {
                    self.b.compound_type = COMPOUND_AVERAGE;
                }
            } else if n == 0 {
                self.b.compound_type = COMPOUND_DIFFWTD;
            } else {
                self.b.compound_type = self.sd.symbol(
                    Mode::F.compound_type,
                    &mut self.cdf.compound_type[usize::from(self.b.mi_size)],
                ) as u8;
            }
            if self.b.compound_type == COMPOUND_WEDGE {
                self.b.wedge_index = self.sd.symbol(
                    Mode::F.wedge_index,
                    &mut self.cdf.wedge_index[usize::from(self.b.mi_size)],
                );
                self.b.wedge_sign = self.sd.literal(Mode::F.wedge_sign, 1) as usize;
            } else if self.b.compound_type == COMPOUND_DIFFWTD {
                self.b.mask_type = self.sd.literal(Mode::F.mask_type, 1) == 1;
            }
        } else if self.b.interintra {
            self.b.compound_type = if self.b.wedge_interintra {
                COMPOUND_WEDGE
            } else {
                COMPOUND_INTRA
            };
        } else {
            self.b.compound_type = COMPOUND_AVERAGE;
        }
    }

    fn comp_group_idx_ctx(&self) -> usize {
        let b = &self.b;
        let mut ctx = 0;
        if b.avail_u {
            if !b.above_single {
                ctx += usize::from(self.f.mi(b.mi_row - 1, b.mi_col).comp_group_idx);
            } else if b.above_ref_frame[0] == ALTREF_FRAME {
                ctx += 3;
            }
        }
        if b.avail_l {
            if !b.left_single {
                ctx += usize::from(self.f.mi(b.mi_row, b.mi_col - 1).comp_group_idx);
            } else if b.left_ref_frame[0] == ALTREF_FRAME {
                ctx += 3;
            }
        }
        ctx.min(5)
    }

    fn compound_idx_ctx(&self) -> usize {
        let b = &self.b;
        let h = self.hdr;
        let fwd = crate::decode::frame_header::FrameHeader::relative_dist(
            self.seq,
            h.order_hints[b.ref_frame[0] as usize],
            h.order_hint,
        )
        .abs();
        let bck = crate::decode::frame_header::FrameHeader::relative_dist(
            self.seq,
            h.order_hints[b.ref_frame[1].max(0) as usize],
            h.order_hint,
        )
        .abs();
        let mut ctx = if fwd == bck { 3 } else { 0 };
        if b.avail_u {
            if !b.above_single {
                ctx += usize::from(self.f.mi(b.mi_row - 1, b.mi_col).compound_idx);
            } else if b.above_ref_frame[0] == ALTREF_FRAME {
                ctx += 1;
            }
        }
        if b.avail_l {
            if !b.left_single {
                ctx += usize::from(self.f.mi(b.mi_row, b.mi_col - 1).compound_idx);
            } else if b.left_ref_frame[0] == ALTREF_FRAME {
                ctx += 1;
            }
        }
        ctx.min(5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_ids_are_deinterleaved_around_the_prediction() {
        // With no prediction the value is as read
        assert_eq!(neg_deinterleave(3, 0, 8), 3);
        // Around a prediction of 3: 0, 4, 2, 5, 1, 6, 0... alternate sides
        let got: Vec<i32> = (0..8).map(|d| neg_deinterleave(d, 3, 8)).collect();
        assert_eq!(got, vec![3, 4, 2, 5, 1, 6, 0, 7]);
        // At the top of the range it counts down
        assert_eq!(neg_deinterleave(0, 7, 8), 7);
        assert_eq!(neg_deinterleave(2, 7, 8), 5);
        // Above the middle, values past the far side count down from the top
        let got: Vec<i32> = (0..8).map(|d| neg_deinterleave(d, 5, 8)).collect();
        assert_eq!(got, vec![5, 6, 4, 7, 3, 2, 1, 0]);
    }

    #[test]
    fn directional_modes_and_backward_references() {
        assert!(!is_directional_mode(DC_PRED));
        assert!(is_directional_mode(V_PRED) && is_directional_mode(D67_PRED));
        assert!(!is_directional_mode(SMOOTH_PRED));
        assert!(
            check_backward(BWDREF_FRAME)
                && check_backward(ALTREF_FRAME)
                && !check_backward(GOLDEN_FRAME)
        );
        assert_eq!(
            (
                ref_count_ctx(1, 2),
                ref_count_ctx(2, 2),
                ref_count_ctx(3, 2)
            ),
            (0, 1, 2)
        );
    }
}

/// Frames of random sizes, formats and tools, decoded from tiles of random data and filtered, never panic and leave
/// every sample within the bit depth: what fuzzing the fixtures misses, as their headers stay close to the original.
#[cfg(test)]
mod random_frames {
    use crate::decode::cdfs::Cdfs;
    use crate::decode::consts::*;
    use crate::decode::frame::{FrameBuf, FrameState, LrUnit};
    use crate::decode::frame_header::{FrameHeader, default_gm_params};
    use crate::decode::refs::{RefSlot, SavedFrame};

    use crate::decode::tile::{TileBounds, TileDecoder};
    use std::sync::Arc;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn flag(&mut self) -> bool {
            self.next() >> 20 & 1 == 1
        }
        fn range(&mut self, lo: i64, hi: i64) -> i64 {
            lo + (self.next() % ((hi - lo + 1) as u64)) as i64
        }
    }

    fn dim(r: &mut Rng) -> u32 {
        const D: [u32; 16] = [1, 2, 3, 7, 8, 9, 15, 16, 17, 33, 63, 64, 65, 100, 129, 200];
        if r.below(3) == 0 {
            1 + r.below(260) as u32
        } else {
            D[r.below(16) as usize]
        }
    }

    /// Makes and decodes one frame: whether its tiles decoded without an error.
    fn run(seed: u64) -> bool {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..8 {
            r.next();
        }
        let mut seq = crate::decode::sequence::test_sequence();
        seq.color_config.bit_depth =
            crate::seq::Av1BitDepth::try_from_u8([8, 10, 12][r.below(3) as usize]).unwrap();
        let fmt = r.below(4);
        seq.color_config.mono_chrome = fmt == 3;
        seq.color_config.subsampling_x = fmt != 0;
        seq.color_config.subsampling_y = fmt >= 2;
        seq.tools.use_128x128_superblock = r.flag();
        seq.tools.enable_filter_intra = r.flag();
        seq.tools.enable_intra_edge_filter = r.flag();
        seq.tools.enable_interintra_compound = r.flag();
        seq.tools.enable_masked_compound = r.flag();
        seq.tools.enable_warped_motion = r.flag();
        seq.tools.enable_dual_filter = r.flag();
        seq.tools.order_hint_bits = if r.flag() { 1 + r.below(8) as u8 } else { 0 };
        seq.tools.enable_jnt_comp = seq.tools.order_hint_bits != 0 && r.flag();
        seq.tools.enable_ref_frame_mvs = seq.tools.order_hint_bits != 0 && r.flag();
        seq.tools.enable_superres = r.flag();
        seq.tools.enable_cdef = r.flag();
        seq.tools.enable_restoration = r.flag();
        let bd = seq.color_config.bit_depth.as_u8();
        let pmax = (1u64 << bd) - 1;
        let (sx, sy) = (
            usize::from(seq.color_config.subsampling_x),
            usize::from(seq.color_config.subsampling_y),
        );
        let num_planes = seq.color_config.num_planes();
        let sb = if seq.tools.use_128x128_superblock {
            128
        } else {
            64
        };

        let mut h = FrameHeader::default();
        h.gm_params = default_gm_params();
        h.prev_gm_params = default_gm_params();
        h.upscaled_width = dim(&mut r);
        h.frame_height = dim(&mut r);
        h.frame_width = h.upscaled_width;
        if seq.tools.enable_superres && r.below(3) == 0 {
            h.use_superres = true;
            h.superres_denom = 9 + r.below(8) as u32;
            h.frame_width = (h.upscaled_width * 8 + h.superres_denom / 2) / h.superres_denom;
        } else {
            h.superres_denom = 8;
        }
        h.mi_cols = 2 * ((h.frame_width as usize + 7) >> 3);
        h.mi_rows = 2 * ((h.frame_height as usize + 7) >> 3);
        h.frame_is_intra = r.below(3) == 0;
        h.allow_screen_content_tools = r.flag();
        h.allow_intrabc =
            h.frame_is_intra && h.allow_screen_content_tools && !h.use_superres && r.flag();
        h.force_integer_mv = h.frame_is_intra || (h.allow_screen_content_tools && r.flag());
        h.allow_high_precision_mv = !h.force_integer_mv && r.flag();
        h.interpolation_filter = r.below(5) as u8;
        h.is_motion_mode_switchable = r.flag();
        h.disable_cdf_update = r.below(4) == 0;
        h.order_hint = if seq.tools.order_hint_bits != 0 {
            r.below(1 << seq.tools.order_hint_bits) as u32
        } else {
            0
        };

        // References
        let mut refs: [RefSlot; 8] = std::array::from_fn(|_| RefSlot::default());
        if !h.frame_is_intra {
            for slot in refs.iter_mut() {
                let (rw, rh) = if r.flag() {
                    (h.upscaled_width, h.frame_height)
                } else {
                    let lo_w = h.frame_width.div_ceil(16).max(1);
                    let lo_h = h.frame_height.div_ceil(16).max(1);
                    (
                        r.range(i64::from(lo_w), i64::from(2 * h.frame_width)) as u32,
                        r.range(i64::from(lo_h), i64::from(2 * h.frame_height)) as u32,
                    )
                };
                let mut buf = FrameBuf::new(rw as usize, rh as usize, sb, num_planes, sx, sy, bd);
                let style = r.below(3);
                for p in buf.planes.iter_mut() {
                    for v in p.data.iter_mut() {
                        *v = match style {
                            0 => (r.next() % (pmax + 1)) as u16,
                            1 => pmax as u16,
                            _ => 0,
                        };
                    }
                }
                let mi_cols = 2 * ((rw as usize + 7) >> 3);
                let mi_rows = 2 * ((rh as usize + 7) >> 3);
                let n = mi_cols * mi_rows;
                slot.valid = true;
                slot.upscaled_width = rw;
                slot.frame_height = rh;
                slot.mi_cols = mi_cols;
                slot.mi_rows = mi_rows;
                slot.frame_type = r.below(4) as u8;
                slot.bit_depth = bd;
                slot.subsampling = (
                    seq.color_config.subsampling_x,
                    seq.color_config.subsampling_y,
                );
                slot.order_hint = if seq.tools.order_hint_bits != 0 {
                    r.below(1 << seq.tools.order_hint_bits) as u32
                } else {
                    0
                };
                for o in slot.saved_order_hints.iter_mut() {
                    *o = if seq.tools.order_hint_bits != 0 {
                        r.below(1 << seq.tools.order_hint_bits) as u32
                    } else {
                        0
                    };
                }
                slot.frame = Some(Arc::new(SavedFrame {
                    buf: Arc::new(buf),
                    mf_ref_frames: (0..n).map(|_| r.range(-1, 7) as i8).collect(),
                    mf_mvs: (0..n)
                        .map(|_| [r.range(-4095, 4095) as i32, r.range(-4095, 4095) as i32])
                        .collect(),
                    segment_ids: (0..n).map(|_| r.below(8) as u8).collect(),
                    cdfs: Cdfs::new(0),
                }));
            }
            for i in 0..7 {
                h.ref_frame_idx[i] = r.below(8) as usize;
                let hint = refs[h.ref_frame_idx[i]].order_hint;
                h.order_hints[i + 1] = hint;
                h.ref_frame_sign_bias[i + 1] = seq.tools.order_hint_bits != 0
                    && FrameHeader::relative_dist(&seq, hint, h.order_hint) > 0;
            }
            h.use_ref_frame_mvs = seq.tools.enable_ref_frame_mvs && r.flag();
            h.reference_select = r.flag();
            if h.reference_select && r.flag() {
                h.skip_mode_present = true;
                let a = r.range(1, 6) as i8;
                h.skip_mode_frame = [a, r.range(i64::from(a) + 1, 7) as i8];
            }
            h.allow_warped_motion = seq.tools.enable_warped_motion && r.flag();
            for i in 1..8 {
                let t = r.below(6).min(3) as u8;
                h.gm_type[i] = t;
                if t >= ROTZOOM {
                    h.gm_params[i][2] = (1 << 16) + r.range(-8192, 8192) as i32;
                    h.gm_params[i][3] = r.range(-8192, 8192) as i32;
                    if t == AFFINE {
                        h.gm_params[i][4] = r.range(-8192, 8192) as i32;
                        h.gm_params[i][5] = (1 << 16) + r.range(-8192, 8192) as i32;
                    } else {
                        h.gm_params[i][4] = -h.gm_params[i][3];
                        h.gm_params[i][5] = h.gm_params[i][2];
                    }
                }
                if t >= TRANSLATION {
                    let lim = if r.flag() { 1 << 22 } else { 1 << 12 };
                    h.gm_params[i][0] = r.range(-lim, lim) as i32;
                    h.gm_params[i][1] = r.range(-lim, lim) as i32;
                }
            }
        }
        // Quantizer and segments
        h.base_q_idx = if r.below(4) == 0 {
            0
        } else {
            r.range(1, 255) as i32
        };
        if r.below(3) != 0 {
            h.delta_q_y_dc = if r.flag() { 0 } else { r.range(-64, 63) as i32 };
            h.delta_q_u_dc = if r.flag() { 0 } else { r.range(-64, 63) as i32 };
            h.delta_q_u_ac = if r.flag() { 0 } else { r.range(-64, 63) as i32 };
            h.delta_q_v_dc = if r.flag() { 0 } else { r.range(-64, 63) as i32 };
            h.delta_q_v_ac = if r.flag() { 0 } else { r.range(-64, 63) as i32 };
        }
        h.using_qmatrix = r.flag();
        h.segmentation_enabled = r.flag();
        if h.segmentation_enabled {
            h.segmentation_update_map = h.frame_is_intra || r.flag();
            h.segmentation_temporal_update =
                !h.frame_is_intra && h.segmentation_update_map && r.flag();
            for s in 0..8 {
                for f in 0..8 {
                    if r.below(5) == 0 {
                        h.seg.enabled[s][f] = true;
                        h.seg.data[s][f] = match f {
                            0 => r.range(-255, 255) as i32,
                            1..=4 => r.range(-63, 63) as i32,
                            5 => r.range(0, 7) as i32,
                            _ => 0,
                        };
                        h.last_active_seg_id = s as u8;
                        if f >= SEG_LVL_REF_FRAME {
                            h.seg_id_pre_skip = true;
                        }
                    }
                }
            }
        }
        let no_deltas = h.delta_q_y_dc == 0
            && h.delta_q_u_dc == 0
            && h.delta_q_u_ac == 0
            && h.delta_q_v_dc == 0
            && h.delta_q_v_ac == 0;
        h.coded_lossless = true;
        for s in 0..8 {
            let q = h.qindex(true, s, 0);
            h.lossless_array[s] = q == 0 && no_deltas;
            if !h.lossless_array[s] {
                h.coded_lossless = false;
            }
            for p in 0..3 {
                h.seg_qm_level[p][s] = r.below(16) as u8;
            }
        }
        h.all_lossless = h.coded_lossless && !h.use_superres;
        h.delta_q_present = h.base_q_idx > 0 && r.flag();
        h.delta_q_res = r.below(4) as u32;
        h.delta_lf_present = h.delta_q_present && !h.allow_intrabc && r.flag();
        h.delta_lf_res = r.below(4) as u32;
        h.delta_lf_multi = h.delta_lf_present && r.flag();
        h.tx_mode = if h.coded_lossless {
            ONLY_4X4
        } else if r.flag() {
            TX_MODE_SELECT
        } else {
            TX_MODE_LARGEST
        };
        h.reduced_tx_set = r.flag();
        if !h.coded_lossless && !h.allow_intrabc {
            h.loop_filter_level = [
                r.range(0, 63) as i32,
                r.range(0, 63) as i32,
                r.range(0, 63) as i32,
                r.range(0, 63) as i32,
            ];
            h.loop_filter_sharpness = r.range(0, 7) as i32;
            h.loop_filter_delta_enabled = r.flag();
            for d in h.loop_filter_ref_deltas.iter_mut() {
                *d = r.range(-64, 63) as i32;
            }
            for d in h.loop_filter_mode_deltas.iter_mut() {
                *d = r.range(-64, 63) as i32;
            }
            h.cdef_damping = r.range(3, 6) as i32;
            h.cdef_bits = r.below(4) as u32;
            for i in 0..8 {
                h.cdef_y_pri_strength[i] = r.range(0, 15) as i32;
                h.cdef_y_sec_strength[i] = [0, 1, 2, 4][r.below(4) as usize];
                h.cdef_uv_pri_strength[i] = r.range(0, 15) as i32;
                h.cdef_uv_sec_strength[i] = [0, 1, 2, 4][r.below(4) as usize];
            }
        }
        if !h.all_lossless && !h.allow_intrabc && seq.tools.enable_restoration {
            let size = 64usize << r.below(3);
            let uv_shift = usize::from(sx == 1 && sy == 1 && r.flag());
            for p in 0..num_planes {
                h.frame_restoration_type[p] = r.below(4) as u8;
                h.loop_restoration_size[p] = if p == 0 { size } else { size >> uv_shift };
                if h.frame_restoration_type[p] != 0 {
                    h.uses_lr = true;
                }
            }
        }
        let cur = FrameBuf::new(
            h.frame_width as usize,
            h.frame_height as usize,
            sb,
            num_planes,
            sx,
            sy,
            bd,
        );
        let mut st = FrameState::new(cur, h.mi_rows, h.mi_cols, sb / 4);
        for plane in 0..num_planes {
            if h.frame_restoration_type[plane] != RESTORE_NONE {
                let (px, py) = if plane > 0 {
                    (sx as u32, sy as u32)
                } else {
                    (0, 0)
                };
                let unit = h.loop_restoration_size[plane];
                st.lr_rows[plane] = crate::decode::restoration::count_units(
                    unit,
                    round2(h.frame_height as i32, py) as usize,
                );
                st.lr_cols[plane] = crate::decode::restoration::count_units(
                    unit,
                    round2(h.upscaled_width as i32, px) as usize,
                );
                st.lr[plane] = vec![LrUnit::default(); st.lr_rows[plane] * st.lr_cols[plane]];
            }
        }
        for v in st.prev_segment_ids.iter_mut() {
            *v = r.below(8) as u8;
        }
        if h.use_ref_frame_mvs {
            crate::decode::motion_field::estimate(&mut st, &h, &seq, &refs, &mut || false).unwrap();
        }
        // Tiles
        let sb4 = sb / 4;
        let mut col_starts = vec![0usize];
        let mut row_starts = vec![0usize];
        let mut c = sb4 * (1 + r.below(2) as usize);
        while c < h.mi_cols {
            col_starts.push(c);
            c += sb4 * (1 + r.below(3) as usize);
        }
        col_starts.push(h.mi_cols);
        let mut rr = sb4 * (1 + r.below(2) as usize);
        while rr < h.mi_rows {
            row_starts.push(rr);
            rr += sb4 * (1 + r.below(3) as usize);
        }
        row_starts.push(h.mi_rows);
        let cdfs = Cdfs::new(h.base_q_idx);
        let mut ok = true;
        let style = r.below(8);
        'tiles: for tr in 0..row_starts.len() - 1 {
            for tc in 0..col_starts.len() - 1 {
                let bounds = TileBounds {
                    row_start: row_starts[tr],
                    row_end: row_starts[tr + 1],
                    col_start: col_starts[tc],
                    col_end: col_starts[tc + 1],
                };
                let area =
                    (bounds.row_end - bounds.row_start) * (bounds.col_end - bounds.col_start) * 16;
                let len = if r.below(10) == 0 {
                    r.below(64) as usize
                } else {
                    area * 4 + 4096
                };
                let mut run_left = 0u64;
                let mut run_v = 0u8;
                let data: Vec<u8> = (0..len)
                    .map(|_| match style {
                        0 => 0,
                        1 => 0xff,
                        2 | 3 => {
                            if run_left == 0 {
                                run_left = 1 + r.below(40);
                                run_v = [0u8, 0xff, 0x55, 0x80][r.below(4) as usize]
                                    ^ (r.next() as u8 & if r.flag() { 0xff } else { 0 });
                            }
                            run_left -= 1;
                            run_v
                        }
                        _ => r.next() as u8,
                    })
                    .collect();
                let mut cdf = cdfs.clone();
                let res = TileDecoder::new(&seq, &h, &mut st, &refs, &data, &mut cdf, bounds)
                    .decode_tile(&mut || false);
                if res.is_err() {
                    ok = false;
                    break 'tiles;
                }
            }
        }
        if !ok {
            return false;
        }
        if h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0 {
            crate::decode::loop_filter::filter_frame(&mut st, &h, &seq, &mut || false).unwrap();
        }
        let cdef = crate::decode::cdef::cdef_frame(&st, &h, &seq, &mut || false).unwrap();
        if h.use_superres || h.uses_lr {
            let up_cur = if h.use_superres {
                crate::decode::superres::upscale(&st.cur, &h, sb, &mut || false).unwrap()
            } else {
                st.cur.clone()
            };
            let up_cdef = match &cdef {
                Some(c) if h.use_superres => {
                    crate::decode::superres::upscale(c, &h, sb, &mut || false).unwrap()
                }
                Some(c) => c.clone(),
                None => up_cur.clone(),
            };
            let mut lr = up_cdef.clone();
            crate::decode::restoration::restore_frame(
                &st,
                &h,
                &up_cdef,
                &up_cur,
                &mut lr,
                &mut || false,
            )
            .unwrap();
            assert!(
                lr.planes
                    .iter()
                    .all(|p| p.data.iter().all(|&v| u64::from(v) <= pmax)),
                "lr sample range"
            );
        }
        assert!(
            st.cur
                .planes
                .iter()
                .all(|p| p.data.iter().all(|&v| u64::from(v) <= pmax)),
            "sample range"
        );
        let _ = crate::decode::motion_field::store(&st, &h, &seq, &refs, &mut || false).unwrap();
        true
    }

    #[test]
    fn random_frames_decode_or_fail_without_panicking() {
        let mut panicked = Vec::new();
        let mut decoded = 0;
        for seed in 0..300 {
            match std::panic::catch_unwind(|| run(seed)) {
                Ok(ok) => decoded += usize::from(ok),
                Err(_) => panicked.push(seed),
            }
        }
        assert!(panicked.is_empty(), "seeds that panicked: {panicked:?}");
        // Most tiles of random data are read to their end, so the filters after them are reached too
        assert!(decoded > 100, "only {decoded} of 300 frames decoded");
    }
}
