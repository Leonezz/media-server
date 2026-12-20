//! Inter prediction (section 7.11.3): motion vectors scaled to the reference frame, the 8-tap sub-sample filters,
//! local and global warped motion, compound prediction (average, distance weights, wedges, difference weights),
//! inter-intra blending, and overlapped block motion compensation.

use std::sync::OnceLock;

use crate::decode::Av1Error;
use crate::decode::consts::*;
use crate::decode::frame::Plane;
use crate::decode::frame_header::FrameHeader;
use crate::decode::tables::*;
use crate::decode::tile::TileDecoder;

/// Working buffers kept between blocks, so prediction doesn't allocate.
pub struct Scratch {
    pub pred: Vec<i32>,
    pub coeffs: Vec<i32>,
    pub residual: Vec<i32>,
    pub preds: [Vec<i32>; 2],
    pub intermediate: Vec<i32>,
    pub mask: Vec<u8>,
    pub obmc: Vec<i32>,
}

impl Scratch {
    /// Takes the buffers out, leaving empty ones (that allocate nothing) in their place.
    pub fn take(&mut self) -> Scratch {
        std::mem::replace(
            self,
            Scratch {
                pred: Vec::new(),
                coeffs: Vec::new(),
                residual: Vec::new(),
                preds: [Vec::new(), Vec::new()],
                intermediate: Vec::new(),
                mask: Vec::new(),
                obmc: Vec::new(),
            },
        )
    }
}

impl Default for Scratch {
    fn default() -> Scratch {
        Scratch {
            pred: vec![0; 64 * 64],
            coeffs: vec![0; 64 * 64],
            residual: vec![0; 64 * 64],
            preds: [vec![0; 128 * 128], vec![0; 128 * 128]],
            intermediate: vec![0; (2 * 128 + 16) * 128],
            mask: vec![0; 128 * 128],
            obmc: vec![0; 128 * 128],
        }
    }
}

/// The rounding of the two filter passes and of the result (`InterRound0`, `InterRound1`, `InterPostRound`).
#[derive(Clone, Copy)]
struct Rounding {
    r0: u32,
    r1: u32,
    post: u32,
}

fn rounding(is_compound: bool, bit_depth: u32) -> Rounding {
    let mut r0 = 3;
    let mut r1 = if is_compound { 7 } else { 11 };
    if bit_depth == 12 {
        r0 += 2;
        if !is_compound {
            r1 -= 2;
        }
    }
    Rounding {
        r0,
        r1,
        post: 14 - (r0 + r1),
    }
}

/// `resolve divisor`: a factor and shift that divide by d.
fn resolve_divisor(d: i64) -> (u32, i64) {
    let a = d.unsigned_abs().max(1);
    let n = 63 - a.leading_zeros();
    let e = a - (1u64 << n);
    let f = if n > 8 {
        ((e + (1 << (n - 9))) >> (n - 8)) as usize
    } else {
        (e << (8 - n)) as usize
    };
    let factor = i64::from(DIV_LUT[f.min(256)]);
    (n + 14, if d < 0 { -factor } else { factor })
}

/// The setup shear process: whether a warp is usable, and its shears alpha, beta, gamma, delta.
pub fn setup_shear(wp: &[i32; 6]) -> (bool, [i32; 4]) {
    let alpha0 = (wp[2] - (1 << WARPEDMODEL_PREC_BITS)).clamp(-32768, 32767);
    let beta0 = wp[3].clamp(-32768, 32767);
    let (div_shift, div_factor) = resolve_divisor(i64::from(wp[2]));
    let v = i128::from(wp[4]) << WARPEDMODEL_PREC_BITS;
    let gamma0 = r2s128(v * i128::from(div_factor), div_shift).clamp(-32768, 32767) as i32;
    let w = i128::from(wp[3]) * i128::from(wp[4]);
    let delta0 = (i128::from(wp[5])
        - r2s128(w * i128::from(div_factor), div_shift)
        - (1 << WARPEDMODEL_PREC_BITS))
        .clamp(-32768, 32767) as i32;
    let reduce = |v: i32| round2_signed(v, 6) << 6;
    let (alpha, beta, gamma, delta) = (
        reduce(alpha0),
        reduce(beta0),
        reduce(gamma0),
        reduce(delta0),
    );
    let valid = 4 * alpha.abs() + 7 * beta.abs() < (1 << WARPEDMODEL_PREC_BITS)
        && 4 * gamma.abs() + 4 * delta.abs() < (1 << WARPEDMODEL_PREC_BITS);
    (valid, [alpha, beta, gamma, delta])
}

fn r2s128(x: i128, n: u32) -> i128 {
    let n = n.min(120);
    if n == 0 {
        return x;
    }
    if x >= 0 {
        (x + (1 << (n - 1))) >> n
    } else {
        -((-x + (1 << (n - 1))) >> n)
    }
}

/// The wedge masks for every block size, sign and wedge (`WedgeMasks`), made once.
pub struct WedgeMasks {
    /// Indexed by block size, then sign, then wedge: w * h values each.
    masks: Vec<Vec<Vec<Vec<u8>>>>,
}

impl WedgeMasks {
    fn get() -> &'static WedgeMasks {
        static MASKS: OnceLock<WedgeMasks> = OnceLock::new();
        MASKS.get_or_init(WedgeMasks::build)
    }

    fn build() -> WedgeMasks {
        const SIZE: usize = 64;
        let mut master = vec![[0u8; SIZE * SIZE]; 6];
        let (horizontal, vertical, oblique27, oblique63, oblique117, oblique153) =
            (0, 1, 2, 3, 4, 5);
        for j in 0..SIZE {
            let mut shift = (SIZE / 4) as isize;
            let mut i = 0;
            while i < SIZE {
                let at = |s: isize| (j as isize - s).clamp(0, SIZE as isize - 1) as usize;
                master[oblique63][i * SIZE + j] = WEDGE_MASTER_OBLIQUE_EVEN[at(shift)] as u8;
                shift -= 1;
                master[oblique63][(i + 1) * SIZE + j] = WEDGE_MASTER_OBLIQUE_ODD[at(shift)] as u8;
                master[vertical][i * SIZE + j] = WEDGE_MASTER_VERTICAL[j] as u8;
                master[vertical][(i + 1) * SIZE + j] = WEDGE_MASTER_VERTICAL[j] as u8;
                i += 2;
            }
        }
        for i in 0..SIZE {
            for j in 0..SIZE {
                let msk = master[oblique63][i * SIZE + j];
                master[oblique27][j * SIZE + i] = msk;
                master[oblique117][i * SIZE + SIZE - 1 - j] = 64 - msk;
                master[oblique153][(SIZE - 1 - j) * SIZE + i] = 64 - msk;
                master[horizontal][j * SIZE + i] = master[vertical][i * SIZE + j];
            }
        }
        let mut masks = vec![Vec::new(); 22];
        for bsize in BLOCK_8X8..22 {
            if WEDGE_BITS[usize::from(bsize)] == 0 {
                continue;
            }
            let w = block_width(bsize);
            let h = block_height(bsize);
            let shape = match bh4(bsize).cmp(&bw4(bsize)) {
                std::cmp::Ordering::Greater => 0,
                std::cmp::Ordering::Less => 1,
                std::cmp::Ordering::Equal => 2,
            };
            let mut signs = vec![vec![Vec::new(); 16], vec![Vec::new(); 16]];
            for wedge in 0..16 {
                let code = WEDGE_CODEBOOK[shape][wedge];
                let dir = usize::from(code[0]);
                let xoff = SIZE / 2 - ((usize::from(code[1]) * w) >> 3);
                let yoff = SIZE / 2 - ((usize::from(code[2]) * h) >> 3);
                let mut sum = 0usize;
                for i in 0..w {
                    sum += usize::from(master[dir][yoff * SIZE + xoff + i]);
                }
                for i in 1..h {
                    sum += usize::from(master[dir][(yoff + i) * SIZE + xoff]);
                }
                let avg = (sum + (w + h - 1) / 2) / (w + h - 1);
                let flip = usize::from(avg < 32);
                let mut a = vec![0u8; w * h];
                let mut b = vec![0u8; w * h];
                for i in 0..h {
                    for j in 0..w {
                        let m = master[dir][(yoff + i) * SIZE + xoff + j];
                        a[i * w + j] = m;
                        b[i * w + j] = 64 - m;
                    }
                }
                signs[flip][wedge] = a;
                signs[1 - flip][wedge] = b;
            }
            masks[usize::from(bsize)] = signs;
        }
        WedgeMasks { masks }
    }

    fn mask(&self, bsize: u8, sign: usize, wedge: usize) -> &[u8] {
        self.masks
            .get(usize::from(bsize))
            .and_then(|s| s.get(sign & 1))
            .and_then(|w| w.get(wedge & 15))
            .map_or(&[], |v| v)
    }
}

pub(crate) struct Warp {
    pub ix: i64,
    pub iy: i64,
    sx: i32,
    sy: i32,
    shear: [i32; 4],
}

impl Warp {
    pub fn new(wp: &[i32; 6], x: usize, y: usize, sx: u32, sy: u32) -> Self {
        let src_x = ((x + 4) << sx) as i64;
        let src_y = ((y + 4) << sy) as i64;
        let dst_x = i64::from(wp[2]) * src_x + i64::from(wp[3]) * src_y + i64::from(wp[0]);
        let dst_y = i64::from(wp[4]) * src_x + i64::from(wp[5]) * src_y + i64::from(wp[1]);
        let x4 = dst_x >> sx;
        let y4 = dst_y >> sy;
        Self {
            ix: x4 >> WARPEDMODEL_PREC_BITS,
            iy: y4 >> WARPEDMODEL_PREC_BITS,
            sx: (x4 & ((1 << WARPEDMODEL_PREC_BITS) - 1)) as i32,
            sy: (y4 & ((1 << WARPEDMODEL_PREC_BITS) - 1)) as i32,
            shear: setup_shear(wp).1,
        }
    }
    pub fn horizontal(&self, x: i32, y: i32) -> &'static [i32; 8] {
        let sxv = self.sx + self.shear[0] * x + self.shear[1] * y;
        &WARPED_FILTERS[(round2(sxv, 10) + 64).clamp(0, 192) as usize]
    }
    pub fn vertical(&self, x: i32, y: i32) -> &'static [i32; 8] {
        let syv = self.sy + self.shear[2] * x + self.shear[3] * y;
        &WARPED_FILTERS[(round2(syv, 10) + 64).clamp(0, 192) as usize]
    }
}

pub(crate) fn overlap_mask(size: usize) -> &'static [i32] {
    match size {
        2 => &OBMC_MASK_2,
        4 => &OBMC_MASK_4,
        8 => &OBMC_MASK_8,
        16 => &OBMC_MASK_16,
        _ => &OBMC_MASK_32,
    }
}

pub(crate) fn effective_filters(w: usize, h: usize, filters: [u8; 2]) -> [usize; 2] {
    let mut fx = filters[1];
    if w <= 4 {
        if fx == EIGHTTAP || fx == EIGHTTAP_SHARP {
            fx = 4;
        } else if fx == EIGHTTAP_SMOOTH {
            fx = 5;
        }
    }
    let mut fy = filters[0];
    if h <= 4 {
        if fy == EIGHTTAP || fy == EIGHTTAP_SHARP {
            fy = 4;
        } else if fy == EIGHTTAP_SMOOTH {
            fy = 5;
        }
    }
    [usize::from(fx.min(5)), usize::from(fy.min(5))]
}

/// The block inter prediction process: the 8-tap filters, in two passes, from `refp` at `(x, y)` in 1/1024ths
/// with steps `(xs, ys)`, into `out` (w by h, stride w).
#[allow(clippy::too_many_arguments)]
fn block_inter(
    refp: &Plane,
    last_x: i64,
    last_y: i64,
    x: i64,
    y: i64,
    xs: i64,
    ys: i64,
    w: usize,
    h: usize,
    filters: [u8; 2],
    rnd: Rounding,
    intermediate: &mut [i32],
    out: &mut [i32],
) {
    let inter_h = ((((h as i64 - 1) * ys + (1 << 10) - 1) >> 10) + 8) as usize;
    let [fx, fy] = effective_filters(w, h, filters);
    let fx = &SUBPEL_FILTERS[fx];
    let fy = &SUBPEL_FILTERS[fy];
    let r0 = rnd.r0;
    let add0 = (1i32 << r0) >> 1;
    let stride = refp.stride;
    let data = &refp.data;
    // Whole rows of taps inside the frame, and no scaling: no clamping needed across
    let fast = xs == 1024 && x >> 10 >= 3 && (x >> 10) + w as i64 + 4 <= last_x;
    let fast_x0 = if fast { ((x >> 10) - 3) as usize } else { 0 };
    let fast_filter = &fx[((x >> 6) & 15) as usize];
    let base_row = y >> 10;
    for r in 0..inter_h.min(intermediate.len() / w.max(1)) {
        let sy = (base_row + r as i64 - 3).clamp(0, last_y) as usize;
        let row = &data[sy * stride..];
        let dst = &mut intermediate[r * w..r * w + w];
        if fast && (x >> 6) & 15 == 0 {
            // A whole-sample position: the filter is the centre tap alone, 128, which rounds away exactly
            for (c, d) in dst.iter_mut().enumerate() {
                *d = (128 * i32::from(row[fast_x0 + c + 3]) + add0) >> r0;
            }
        } else if fast {
            for (c, d) in dst.iter_mut().enumerate() {
                let src = &row[fast_x0 + c..fast_x0 + c + 8];
                let mut s = 0i32;
                for t in 0..8 {
                    s += fast_filter[t] * i32::from(src[t]);
                }
                *d = (s + add0) >> r0;
            }
        } else {
            for (c, d) in dst.iter_mut().enumerate() {
                let p = x + xs * c as i64;
                let filt = &fx[((p >> 6) & 15) as usize];
                let px = p >> 10;
                let mut s = 0i32;
                for t in 0..8 {
                    let sx = (px + t as i64 - 3).clamp(0, last_x) as usize;
                    s += filt[t] * i32::from(row[sx]);
                }
                *d = (s + add0) >> r0;
            }
        }
    }
    let r1 = rnd.r1;
    let add1 = (1i32 << r1) >> 1;
    let rows_made = inter_h.min(intermediate.len() / w.max(1));
    for r in 0..h {
        let p = (y & 1023) + ys * r as i64;
        let filt = &fy[((p >> 6) & 15) as usize];
        let base = (p >> 10) as usize;
        let dst = &mut out[r * w..r * w + w];
        if base + 8 > rows_made {
            dst.fill(0);
            continue;
        }
        let src = &intermediate[base * w..(base + 8) * w];
        if (p >> 6) & 15 == 0 {
            for (c, d) in dst.iter_mut().enumerate() {
                *d = (128 * src[3 * w + c] + add1) >> r1;
            }
            continue;
        }
        for (c, d) in dst.iter_mut().enumerate() {
            let mut s = 0i32;
            for (t, &f) in filt.iter().enumerate() {
                s += f * src[t * w + c];
            }
            *d = (s + add1) >> r1;
        }
    }
}

impl TileDecoder<'_> {
    /// The reference frame's plane, its last column and row, and its size for scaling, for a reference index
    /// (`None` for intra block copy, which reads this frame).
    fn ref_dims(&self, ref_idx: Option<usize>, plane: usize) -> (i64, i64, i64, i64) {
        let (sx, sy) = if plane > 0 {
            (self.sub_x as i64, self.sub_y as i64)
        } else {
            (0, 0)
        };
        match ref_idx {
            Some(idx) => {
                let s = &self.refs[idx];
                let (uw, fh) = (i64::from(s.upscaled_width), i64::from(s.frame_height));
                (((uw + sx) >> sx) - 1, ((fh + sy) >> sy) - 1, uw, fh)
            }
            None => {
                let (w, h) = ((self.f.mi_cols * 4) as i64, (self.f.mi_rows * 4) as i64);
                (
                    ((w + sx) >> sx) - 1,
                    ((h + sy) >> sy) - 1,
                    i64::from(self.hdr.upscaled_width),
                    i64::from(self.hdr.frame_height),
                )
            }
        }
    }

    /// The motion vector scaling process: start position and steps in 1/1024ths of a sample.
    fn scale_mv(
        &self,
        plane: usize,
        ref_w: i64,
        ref_h: i64,
        x: usize,
        y: usize,
        mv: [i32; 2],
    ) -> (i64, i64, i64, i64) {
        let (sx, sy) = if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        };
        let fw = i64::from(self.hdr.frame_width);
        let fh = i64::from(self.hdr.frame_height);
        let x_scale = ((ref_w << 14) + fw / 2) / fw;
        let y_scale = ((ref_h << 14) + fh / 2) / fh;
        let half = 8i64;
        let orig_x = ((x as i64) << 4) + ((2 * i64::from(mv[1])) >> sx) + half;
        let orig_y = ((y as i64) << 4) + ((2 * i64::from(mv[0])) >> sy) + half;
        let base_x = orig_x * x_scale - (half << 14);
        let base_y = orig_y * y_scale - (half << 14);
        let off = (1 << 6) / 2;
        let start_x = round2_signed_64(base_x, 8) + off;
        let start_y = round2_signed_64(base_y, 8) + off;
        (
            start_x,
            start_y,
            round2_signed_64(x_scale, 4),
            round2_signed_64(y_scale, 4),
        )
    }

    fn ref_plane(&self, ref_idx: Option<usize>, plane: usize) -> Option<&Plane> {
        match ref_idx {
            Some(idx) => self.refs[idx]
                .frame
                .as_ref()
                .and_then(|f| f.buf.planes.get(plane)),
            None => self.f.cur.planes.get(plane),
        }
    }

    /// `predict_inter`.
    #[allow(clippy::too_many_arguments)]
    pub fn predict_inter(
        &mut self,
        plane: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        cand_row: usize,
        cand_col: usize,
    ) -> Result<(), Av1Error> {
        let cand = *self.f.mi(cand_row, cand_col);
        let is_compound = cand.ref_frame[1] > INTRA_FRAME;
        let rnd = rounding(is_compound, self.bit_depth);
        if plane == 0 && self.b.motion_mode == LOCALWARP {
            self.warp_estimation();
            if self.b.local_valid {
                self.b.local_valid = setup_shear(&self.b.local_warp_params).0;
            }
        }
        let mut s = self.scratch.take();
        let result = self.predict_inter_with(
            &mut s,
            plane,
            x,
            y,
            w,
            h,
            cand_row,
            cand_col,
            is_compound,
            rnd,
        );
        self.scratch = s;
        result?;
        if self.b.motion_mode == OBMC {
            self.overlapped_motion_compensation(plane, w, h);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn predict_inter_with(
        &mut self,
        s: &mut Scratch,
        plane: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        cand_row: usize,
        cand_col: usize,
        is_compound: bool,
        rnd: Rounding,
    ) -> Result<(), Av1Error> {
        let cand = *self.f.mi(cand_row, cand_col);
        let global = self.b.y_mode == GLOBALMV || self.b.y_mode == GLOBAL_GLOBALMV;
        for ref_list in 0..1 + usize::from(is_compound) {
            let ref_frame = cand.ref_frame[ref_list];
            let rf = ref_frame.clamp(0, 7) as usize;
            let mut global_valid = false;
            if global && self.hdr.gm_type[rf] > TRANSLATION {
                global_valid = setup_shear(&self.hdr.gm_params[rf]).0;
            }
            let use_warp = if w < 8 || h < 8 || self.hdr.force_integer_mv {
                0
            } else if self.b.motion_mode == LOCALWARP && self.b.local_valid {
                1
            } else if global
                && self.hdr.gm_type[rf] > TRANSLATION
                && !self.is_scaled(ref_frame)
                && global_valid
            {
                2
            } else {
                0
            };
            let mv = cand.mv[ref_list];
            let ref_idx = if self.b.use_intrabc {
                None
            } else {
                Some(self.hdr.ref_frame_idx[(rf.max(1) - 1).min(6)])
            };
            if let Some(slot) = ref_idx {
                self.f.used_slots |= 1 << slot;
            }
            let (last_x, last_y, ref_w, ref_h) = self.ref_dims(ref_idx, plane);
            let (start_x, start_y, step_x, step_y) = self.scale_mv(plane, ref_w, ref_h, x, y, mv);
            let warp = if use_warp == 0 {
                None
            } else if use_warp == 1 {
                Some(self.b.local_warp_params)
            } else {
                let rf_block = self.b.ref_frame[ref_list].clamp(0, 7) as usize;
                Some(self.hdr.gm_params[rf_block])
            };
            if let Some(trace) = &mut self.f.inspection {
                trace.prediction(crate::decode::inspect::Prediction {
                    plane: plane as u8,
                    slot: ref_idx.map(|i| i as u8),
                    mv,
                    origin: [x, y],
                    extent: [w, h],
                    start: [start_x, start_y],
                    step: [step_x, step_y],
                    last: [last_x, last_y],
                    filters: cand.interp_filter,
                    warp,
                    shifts: [rnd.r0, rnd.r1, rnd.post],
                    overlap: None,
                });
            }
            let Some(refp) = self.ref_plane(ref_idx, plane) else {
                return Err(Av1Error::Corrupt(
                    "a block refers to a frame that isn't there",
                ));
            };
            let out = &mut s.preds[ref_list];
            if let Some(wp) = warp {
                for i8 in 0..=((h - 1) >> 3) {
                    for j8 in 0..=((w - 1) >> 3) {
                        self.block_warp(
                            refp, last_x, last_y, &wp, plane, x, y, i8, j8, w, h, rnd, out,
                        );
                    }
                }
            } else {
                block_inter(
                    refp,
                    last_x,
                    last_y,
                    start_x,
                    start_y,
                    step_x,
                    step_y,
                    w,
                    h,
                    cand.interp_filter,
                    rnd,
                    &mut s.intermediate,
                    out,
                );
            }
        }
        let is_inter_intra = self.b.is_inter && self.b.ref_frame[1] == INTRA_FRAME;
        let ctype = self.b.compound_type;
        if ctype == COMPOUND_WEDGE && plane == 0 {
            let m = WedgeMasks::get().mask(self.b.mi_size, self.b.wedge_sign, self.b.wedge_index);
            for i in 0..h {
                for j in 0..w {
                    s.mask[i * 128 + j] = m.get(i * w + j).copied().unwrap_or(32);
                }
            }
        } else if ctype == COMPOUND_INTRA {
            let size_scale = 128 / h.max(w);
            for i in 0..h {
                for j in 0..w {
                    s.mask[i * 128 + j] = match self.b.interintra_mode {
                        II_V_PRED => II_WEIGHTS_1D[(i * size_scale).min(127)],
                        II_H_PRED => II_WEIGHTS_1D[(j * size_scale).min(127)],
                        II_SMOOTH_PRED => II_WEIGHTS_1D[(i.min(j) * size_scale).min(127)],
                        _ => 32,
                    } as u8;
                }
            }
        } else if ctype == COMPOUND_DIFFWTD && plane == 0 {
            let shift = (self.bit_depth - 8) + rnd.post;
            for i in 0..h {
                for j in 0..w {
                    let diff = (s.preds[0][i * w + j] - s.preds[1][i * w + j]).abs();
                    let diff = round2(diff, shift);
                    let m = (38 + diff / 16).clamp(0, 64);
                    s.mask[i * 128 + j] = if self.b.mask_type { 64 - m } else { m } as u8;
                }
            }
        }
        let (mut fwd, mut bck) = (0, 0);
        if ctype == COMPOUND_DISTANCE {
            (fwd, bck) = self.distance_weights(&cand.ref_frame);
        }
        let pmax = (1i32 << self.bit_depth) - 1;
        let (sx, sy) = if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        };
        let interintra = self.b.interintra;
        let wedge_ii = self.b.wedge_interintra;
        let p = &mut self.f.cur.planes[plane];
        let (pw, ph, stride) = (p.width, p.height, p.stride);
        let hh = h.min(ph.saturating_sub(y));
        let ww = w.min(pw.saturating_sub(x));
        let mut samples = self.f.inspection.as_mut().and_then(|t| t.samples.as_mut());
        if let Some(samples) = &mut samples {
            for i in 0..hh {
                for j in 0..ww {
                    let idx = (y + i) * stride + x + j;
                    let cell = &mut samples.cells[plane][idx];
                    cell.inter[0] = s.preds[0][i * w + j];
                    if is_compound {
                        cell.inter[1] = s.preds[1][i * w + j];
                    }
                    if is_inter_intra {
                        cell.inter[1] = i32::from(p.data[idx]);
                    }
                    if ctype == COMPOUND_DISTANCE {
                        cell.weight = fwd as u8;
                    }
                }
            }
        }
        if !is_compound && !is_inter_intra {
            for i in 0..hh {
                let row = &mut p.data[(y + i) * stride + x..];
                for j in 0..ww {
                    row[j] = s.preds[0][i * w + j].clamp(0, pmax) as u16;
                }
            }
        } else if ctype == COMPOUND_AVERAGE {
            for i in 0..hh {
                let row = &mut p.data[(y + i) * stride + x..];
                for j in 0..ww {
                    let v = round2(s.preds[0][i * w + j] + s.preds[1][i * w + j], 1 + rnd.post);
                    row[j] = v.clamp(0, pmax) as u16;
                }
            }
        } else if ctype == COMPOUND_DISTANCE {
            for i in 0..hh {
                let row = &mut p.data[(y + i) * stride + x..];
                for j in 0..ww {
                    let v = round2(
                        fwd * s.preds[0][i * w + j] + bck * s.preds[1][i * w + j],
                        4 + rnd.post,
                    );
                    row[j] = v.clamp(0, pmax) as u16;
                }
            }
        } else {
            // Mask blend
            for yy in 0..hh {
                for xx in 0..ww {
                    let mk =
                        |r: usize, c: usize| i32::from(s.mask[(r * 128 + c).min(128 * 128 - 1)]);
                    let m = if (sx == 0 && sy == 0) || (interintra && !wedge_ii) {
                        mk(yy, xx)
                    } else if sx == 1 && sy == 0 {
                        round2(mk(yy, 2 * xx) + mk(yy, 2 * xx + 1), 1)
                    } else {
                        round2(
                            mk(2 * yy, 2 * xx)
                                + mk(2 * yy, 2 * xx + 1)
                                + mk(2 * yy + 1, 2 * xx)
                                + mk(2 * yy + 1, 2 * xx + 1),
                            2,
                        )
                    };
                    let idx = (y + yy) * stride + x + xx;
                    if let Some(s) = &mut samples {
                        s.cells[plane][idx].weight = m as u8;
                    }
                    if interintra {
                        let pred0 = round2(s.preds[0][yy * w + xx], rnd.post).clamp(0, pmax);
                        let pred1 = i32::from(p.data[idx]);
                        p.data[idx] = round2(m * pred1 + (64 - m) * pred0, 6) as u16;
                    } else {
                        let pred0 = s.preds[0][yy * w + xx];
                        let pred1 = s.preds[1][yy * w + xx];
                        p.data[idx] = round2(m * pred0 + (64 - m) * pred1, 6 + rnd.post)
                            .clamp(0, pmax) as u16;
                    }
                }
            }
        }
        Ok(())
    }

    fn distance_weights(&self, refs: &[i8; 2]) -> (i32, i32) {
        let mut dist = [0i32; 2];
        for (i, d) in dist.iter_mut().enumerate() {
            let h = self.hdr.order_hints[refs[i].clamp(0, 7) as usize];
            *d = FrameHeader::relative_dist(self.seq, h, self.hdr.order_hint)
                .abs()
                .clamp(0, MAX_FRAME_DISTANCE);
        }
        let d0 = dist[1];
        let d1 = dist[0];
        let order = usize::from(d0 <= d1);
        if d0 == 0 || d1 == 0 {
            return (QUANT_DIST_LOOKUP[3][order], QUANT_DIST_LOOKUP[3][1 - order]);
        }
        let mut i = 0;
        while i < 3 {
            let c0 = QUANT_DIST_WEIGHT[i][order];
            let c1 = QUANT_DIST_WEIGHT[i][1 - order];
            if order == 1 {
                if d0 * c0 > d1 * c1 {
                    break;
                }
            } else if d0 * c0 < d1 * c1 {
                break;
            }
            i += 1;
        }
        (QUANT_DIST_LOOKUP[i][order], QUANT_DIST_LOOKUP[i][1 - order])
    }

    /// The block warp process for one 8x8 part of the block.
    #[allow(clippy::too_many_arguments)]
    fn block_warp(
        &self,
        refp: &Plane,
        last_x: i64,
        last_y: i64,
        wp: &[i32; 6],
        plane: usize,
        x: usize,
        y: usize,
        i8: usize,
        j8: usize,
        w: usize,
        h: usize,
        rnd: Rounding,
        out: &mut [i32],
    ) {
        let (sx, sy) = if plane > 0 {
            (self.sub_x as u32, self.sub_y as u32)
        } else {
            (0, 0)
        };
        let warp = Warp::new(wp, x + j8 * 8, y + i8 * 8, sx, sy);
        let (ix4, iy4) = (warp.ix, warp.iy);
        let mut inter = [[0i32; 8]; 15];
        for i1 in -7i32..8 {
            let ry = (iy4 + i64::from(i1)).clamp(0, last_y) as usize;
            let row = &refp.data[ry * refp.stride..];
            for i2 in -4i32..4 {
                let filt = warp.horizontal(i2, i1);
                let mut s = 0i32;
                for i3 in 0..8 {
                    let cx = (ix4 + i64::from(i2) - 3 + i3 as i64).clamp(0, last_x) as usize;
                    s += filt[i3] * i32::from(row[cx]);
                }
                inter[(i1 + 7) as usize][(i2 + 4) as usize] = round2(s, rnd.r0);
            }
        }
        let lim_y = 4.min(h as i32 - i8 as i32 * 8 - 4);
        let lim_x = 4.min(w as i32 - j8 as i32 * 8 - 4);
        for i1 in -4..lim_y {
            for i2 in -4..lim_x {
                let filt = warp.vertical(i2, i1);
                let mut s = 0i32;
                for i3 in 0..8 {
                    s += filt[i3] * inter[(i1 + i3 as i32 + 4) as usize][(i2 + 4) as usize];
                }
                let oy = (i8 as i32 * 8 + i1 + 4) as usize;
                let ox = (j8 as i32 * 8 + i2 + 4) as usize;
                out[oy * w + ox] = round2(s, rnd.r1);
            }
        }
    }

    /// The warp estimation process: a least squares fit of the local warp to the samples.
    fn warp_estimation(&mut self) {
        let b = self.b.clone();
        let mut a = [[0i64; 2]; 2];
        let mut bx = [0i64; 2];
        let mut by = [0i64; 2];
        let mid_y = (b.mi_row * 4 + b.bh4 * 2) as i64 - 1;
        let mid_x = (b.mi_col * 4 + b.bw4 * 2) as i64 - 1;
        let suy = mid_y * 8;
        let sux = mid_x * 8;
        let duy = suy + i64::from(b.mv[0][0]);
        let dux = sux + i64::from(b.mv[0][1]);
        let ls = |a: i64, b: i64| ((a * b) >> 2) + (a + b);
        for i in 0..b.num_samples.min(8) {
            let c = b.cand_list[i];
            let sy = i64::from(c[0]) - suy;
            let sx = i64::from(c[1]) - sux;
            let dy = i64::from(c[2]) - duy;
            let dx = i64::from(c[3]) - dux;
            if (sx - dx).abs() < 256 && (sy - dy).abs() < 256 {
                a[0][0] += ls(sx, sx) + 8;
                a[0][1] += ls(sx, sy) + 4;
                a[1][1] += ls(sy, sy) + 8;
                bx[0] += ls(sx, dx) + 8;
                bx[1] += ls(sy, dx) + 4;
                by[0] += ls(sx, dy) + 4;
                by[1] += ls(sy, dy) + 8;
            }
        }
        let det = a[0][0] * a[1][1] - a[0][1] * a[0][1];
        if det == 0 {
            self.b.local_valid = false;
            return;
        }
        self.b.local_valid = true;
        let (shift, factor) = resolve_divisor(det);
        let mut div_shift = shift as i64 - i64::from(WARPEDMODEL_PREC_BITS);
        let mut div_factor = i128::from(factor);
        if div_shift < 0 {
            div_factor <<= -div_shift;
            div_shift = 0;
        }
        let div = |v: i128| r2s128(v * div_factor, div_shift as u32);
        let clamp = |v: i128, lo: i128, hi: i128| v.clamp(lo, hi) as i32;
        let nd = 1i128 << 13;
        let one = 1i128 << WARPEDMODEL_PREC_BITS;
        let (a00, a01, a11) = (
            i128::from(a[0][0]),
            i128::from(a[0][1]),
            i128::from(a[1][1]),
        );
        let p2 = clamp(
            div(a11 * i128::from(bx[0]) - a01 * i128::from(bx[1])),
            one - nd + 1,
            one + nd - 1,
        );
        let p3 = clamp(
            div(-a01 * i128::from(bx[0]) + a00 * i128::from(bx[1])),
            -nd + 1,
            nd - 1,
        );
        let p4 = clamp(
            div(a11 * i128::from(by[0]) - a01 * i128::from(by[1])),
            -nd + 1,
            nd - 1,
        );
        let p5 = clamp(
            div(-a01 * i128::from(by[0]) + a00 * i128::from(by[1])),
            one - nd + 1,
            one + nd - 1,
        );
        let mvx = i64::from(b.mv[0][1]);
        let mvy = i64::from(b.mv[0][0]);
        let vx = mvx * (1 << (WARPEDMODEL_PREC_BITS - 3))
            - (mid_x * (i64::from(p2) - (1 << WARPEDMODEL_PREC_BITS)) + mid_y * i64::from(p3));
        let vy = mvy * (1 << (WARPEDMODEL_PREC_BITS - 3))
            - (mid_x * i64::from(p4) + mid_y * (i64::from(p5) - (1 << WARPEDMODEL_PREC_BITS)));
        let clamp_t = 1i64 << 23;
        self.b.local_warp_params = [
            vx.clamp(-clamp_t, clamp_t - 1) as i32,
            vy.clamp(-clamp_t, clamp_t - 1) as i32,
            p2,
            p3,
            p4,
            p5,
        ];
    }

    /// The overlapped motion compensation process.
    fn overlapped_motion_compensation(&mut self, plane: usize, w: usize, h: usize) {
        let (sx, sy) = if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        };
        let rnd = rounding(false, self.bit_depth);
        let mut s = self.scratch.take();
        let b = self.b.clone();
        if b.avail_u && plane_residual_size(b.mi_size, sx, sy) >= BLOCK_8X8 {
            let mut x4 = b.mi_col;
            let y4 = b.mi_row;
            let mut count = 0;
            let limit = 4.min(usize::from(MI_WIDTH_LOG2[usize::from(b.mi_size)]));
            while count < limit && x4 < self.f.mi_cols.min(b.mi_col + b.bw4) {
                let cand_row = b.mi_row - 1;
                let cand_col = x4 | 1;
                let cand_sz = self.f.mi(cand_row, cand_col).mi_size;
                let step4 = bw4(cand_sz).clamp(2, 16);
                if self.f.mi(cand_row, cand_col).ref_frame[0] > INTRA_FRAME {
                    count += 1;
                    let pred_w = w.min((step4 * 4) >> sx);
                    let pred_h = (h >> 1).min(32 >> sy);
                    self.predict_overlap(
                        &mut s, plane, cand_row, cand_col, x4, y4, pred_w, pred_h, 0, rnd,
                    );
                }
                x4 += step4;
            }
        }
        if b.avail_l {
            let x4 = b.mi_col;
            let mut y4 = b.mi_row;
            let mut count = 0;
            let limit = 4.min(usize::from(MI_HEIGHT_LOG2[usize::from(b.mi_size)]));
            while count < limit && y4 < self.f.mi_rows.min(b.mi_row + b.bh4) {
                let cand_col = b.mi_col - 1;
                let cand_row = y4 | 1;
                let cand_sz = self.f.mi(cand_row, cand_col).mi_size;
                let step4 = bh4(cand_sz).clamp(2, 16);
                if self.f.mi(cand_row, cand_col).ref_frame[0] > INTRA_FRAME {
                    count += 1;
                    let pred_w = (w >> 1).min(32 >> sx);
                    let pred_h = h.min((step4 * 4) >> sy);
                    self.predict_overlap(
                        &mut s, plane, cand_row, cand_col, x4, y4, pred_w, pred_h, 1, rnd,
                    );
                }
                y4 += step4;
            }
        }
        self.scratch = s;
    }

    #[allow(clippy::too_many_arguments)]
    fn predict_overlap(
        &mut self,
        s: &mut Scratch,
        plane: usize,
        cand_row: usize,
        cand_col: usize,
        x4: usize,
        y4: usize,
        pred_w: usize,
        pred_h: usize,
        pass: u8,
        rnd: Rounding,
    ) {
        let (sx, sy) = if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        };
        let cand = *self.f.mi(cand_row, cand_col);
        let mv = cand.mv[0];
        let slot = self.hdr.ref_frame_idx[(cand.ref_frame[0].clamp(1, 7) - 1) as usize];
        self.f.used_slots |= 1 << slot;
        let ref_idx = Some(slot);
        let pred_x = (x4 * 4) >> sx;
        let pred_y = (y4 * 4) >> sy;
        let (last_x, last_y, ref_w, ref_h) = self.ref_dims(ref_idx, plane);
        let (start_x, start_y, step_x, step_y) =
            self.scale_mv(plane, ref_w, ref_h, pred_x, pred_y, mv);
        if let Some(trace) = &mut self.f.inspection {
            trace.prediction(crate::decode::inspect::Prediction {
                plane: plane as u8,
                slot: Some(slot as u8),
                mv,
                origin: [pred_x, pred_y],
                extent: [pred_w, pred_h],
                start: [start_x, start_y],
                step: [step_x, step_y],
                last: [last_x, last_y],
                filters: cand.interp_filter,
                warp: None,
                shifts: [rnd.r0, rnd.r1, rnd.post],
                overlap: Some(pass),
            });
        }
        let Some(refp) = self.ref_plane(ref_idx, plane) else {
            return;
        };
        block_inter(
            refp,
            last_x,
            last_y,
            start_x,
            start_y,
            step_x,
            step_y,
            pred_w,
            pred_h,
            cand.interp_filter,
            rnd,
            &mut s.intermediate,
            &mut s.obmc,
        );
        let mask = overlap_mask(if pass == 0 { pred_h } else { pred_w });
        let pmax = (1i32 << self.bit_depth) - 1;
        let p = &mut self.f.cur.planes[plane];
        for i in 0..pred_h {
            if pred_y + i >= p.height {
                break;
            }
            for j in 0..pred_w {
                if pred_x + j >= p.width {
                    break;
                }
                let obmc = s.obmc[i * pred_w + j].clamp(0, pmax);
                let m = if pass == 0 {
                    mask[i.min(mask.len() - 1)]
                } else {
                    mask[j.min(mask.len() - 1)]
                };
                let cur = i32::from(p.at(pred_x + j, pred_y + i));
                p.set(
                    pred_x + j,
                    pred_y + i,
                    round2(m * cur + (64 - m) * obmc, 6) as u16,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_follows_bit_depth_and_compound() {
        let r = rounding(false, 8);
        assert_eq!((r.r0, r.r1, r.post), (3, 11, 0));
        let r = rounding(true, 10);
        assert_eq!((r.r0, r.r1, r.post), (3, 7, 4));
        let r = rounding(false, 12);
        assert_eq!((r.r0, r.r1, r.post), (5, 9, 0));
    }

    #[test]
    fn divisors_and_shears() {
        // Dividing by 1 << 16: the table's first entry, shifted by 16 + 14
        assert_eq!(resolve_divisor(1 << 16), (30, 16384));
        assert_eq!(resolve_divisor(-(1 << 16)), (30, -16384));
        // The identity warp shears nothing and is valid
        let (valid, s) = setup_shear(&[0, 0, 1 << 16, 0, 0, 1 << 16]);
        assert!(valid);
        assert_eq!(s, [0, 0, 0, 0]);
        // A warp that stretches too far isn't
        let (valid, _) = setup_shear(&[0, 0, 1 << 17, 1 << 14, 0, 1 << 16]);
        assert!(!valid);
    }

    #[test]
    fn wedge_masks_pair_up_to_64() {
        let m = WedgeMasks::get();
        for bsize in [BLOCK_8X8, 9u8, 18, 19] {
            for wedge in 0..16 {
                let a = m.mask(bsize, 0, wedge);
                let b = m.mask(bsize, 1, wedge);
                assert_eq!(a.len(), block_width(bsize) * block_height(bsize));
                assert!(a.iter().zip(b).all(|(x, y)| x + y == 64));
                assert!(a.iter().any(|&v| v < 32) && a.iter().any(|&v| v > 32));
            }
        }
        assert!(m.mask(BLOCK_4X4, 0, 0).is_empty());
    }

    #[test]
    fn whole_sample_motion_copies_the_reference() {
        let mut p = Plane::new(32, 32);
        for (i, v) in p.data.iter_mut().enumerate() {
            *v = (i % 251) as u16;
        }
        let mut inter = vec![0; 300 * 128];
        let mut out = vec![0; 16 * 16];
        // From (5, 7) in whole samples, 1/1024ths, no scaling
        block_inter(
            &p,
            31,
            31,
            5 << 10,
            7 << 10,
            1024,
            1024,
            8,
            8,
            [EIGHTTAP; 2],
            rounding(false, 8),
            &mut inter,
            &mut out,
        );
        for r in 0..8 {
            for c in 0..8 {
                assert_eq!(out[r * 8 + c], i32::from(p.at(5 + c, 7 + r)));
            }
        }
        // Past the edges, the edge samples go on
        block_inter(
            &p,
            31,
            31,
            -(40 << 10),
            30 << 10,
            1024,
            1024,
            4,
            4,
            [BILINEAR; 2],
            rounding(false, 8),
            &mut inter,
            &mut out,
        );
        assert_eq!(out[0], i32::from(p.at(0, 30)));
        assert_eq!(out[3 * 4], i32::from(p.at(0, 31)));
    }
}
