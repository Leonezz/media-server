//! Quantization, integer transforms, RDPCM and reconstruction (§8.6).

use super::{
    Cabac, DecodeError, Frame, Rect, Result, Syntax,
    coding::chroma_qp,
    residual::{Coding, coordinate},
    trace::{Residual, ResidualInput, Scan, Transform, TransformKind},
};

#[derive(Clone, Copy)]
pub(super) struct ComponentBlock {
    pub rect: Rect,
    pub plane: usize,
    pub mode: Option<u8>,
    pub bypass: bool,
}

// §8.6.8.2. Equal bit depths are guaranteed by the active SPS.
// Transform bypass is reversible and omits the two chroma upshifts.
fn inverse_colour(planes: &mut [[i32; 1024]; 3], count: usize, limit: i32, bypass: bool) {
    let [y, cb, cr] = planes;
    let clip = |v: i32| v.clamp(-limit, limit - 1);
    for i in 0..count {
        let u = clip(cb[i]) << u8::from(!bypass);
        let v = clip(cr[i]) << u8::from(!bypass);
        let tmp = clip(y[i]) - (u >> 1);
        y[i] = tmp + u;
        cb[i] = tmp - (v >> 1);
        cr[i] = v + cb[i];
    }
}

// Equations 8-316 and 8-318–321. Cosine rows are reflections of the
// first column across the quarter-period, with a separate DC gain.
const DST: [[i32; 4]; 4] = [
    [29, 55, 74, 84],
    [74, 74, 0, -74],
    [84, -29, -74, 55],
    [55, -84, 74, -29],
];
const DCT: [[i32; 32]; 32] = {
    let first = [
        64, 90, 90, 90, 89, 88, 87, 85, 83, 82, 80, 78, 75, 73, 70, 67, 64, 61, 57, 54, 50, 46, 43,
        38, 36, 31, 25, 22, 18, 13, 9, 4,
    ];
    let mut basis = [[0; 32]; 32];
    let mut k = 0;
    while k < 32 {
        let mut x = 0;
        while x < 32 {
            let p = (k * (2 * x + 1)) % 128;
            let q = if p > 64 { 128 - p } else { p };
            basis[k][x] = if q > 32 { -first[64 - q] } else { first[q] };
            x += 1;
        }
        k += 1;
    }
    basis
};

fn inverse(input: &[i32], output: &mut [i32], n: usize, dst: bool, limit: i32, shift: u32) {
    let round = 1 << (shift - 1);
    if !dst && input[1..].iter().all(|&v| v == 0) {
        let dc = ((input[0] * 64 + 64) >> 7).clamp(-limit, limit - 1);
        output.fill((dc * 64 + round) >> shift);
        return;
    }
    // Column pass followed by the separately clipped and rounded row pass.
    // A 16-bit extended-precision coefficient fits in 22 magnitude bits.
    // Each product fits in i32, but a 32-term sum can exceed it in either pass.
    let mut temp = [0i64; 1024];
    let temp = &mut temp[..n * n];
    let basis = |k: usize| -> &[i32] { if dst { &DST[k] } else { &DCT[k * 32 / n][..n] } };
    for (k, row) in input.chunks_exact(n).enumerate() {
        let coeff = basis(k);
        for (x, &v) in row.iter().enumerate() {
            if v != 0 {
                for (y, &weight) in coeff.iter().enumerate() {
                    temp[y * n + x] += i64::from(v * weight);
                }
            }
        }
    }
    for (row, out) in temp.chunks_exact(n).zip(output.chunks_exact_mut(n)) {
        let mut sums = [i64::from(round); 32];
        let sums = &mut sums[..n];
        for (k, &v) in row.iter().enumerate() {
            let value = ((v + 64) >> 7).clamp(-i64::from(limit), i64::from(limit - 1)) as i32;
            if value != 0 {
                for (dst, &weight) in sums.iter_mut().zip(basis(k)) {
                    *dst += i64::from(value * weight);
                }
            }
        }
        for (dst, &v) in out.iter_mut().zip(sums.iter()) {
            *dst = (v >> shift) as i32;
        }
    }
}

impl Frame<'_, '_> {
    fn scale_matrix(&self, n: usize, plane: usize, inter: bool, skip: bool) -> ([u8; 64], u8) {
        if !self.sps.scaling_list_enabled_flag || (skip && n > 4) {
            return ([16; 64], 16);
        }
        let side = n.min(8);
        // Equations 7-50 and 7-51 derive the 32×32 chroma matrix and
        // DC coefficient from the corresponding 16×16 list.
        let size = if n == 32 && plane != 0 {
            2
        } else {
            n.ilog2() as usize - 2
        };
        let id = usize::from(inter) * 3 + plane;
        let lists = self
            .pps
            .scaling_lists
            .as_ref()
            .or(self.sps.scaling_lists.as_ref());
        let scale = lists.map_or_else(
            || crate::slice::parameters::ScalingMatrix::inferred(size, id),
            |l| l[size][id],
        );
        let mut matrix = [16; 64];
        for (i, &value) in scale.coefficients[..side * side].iter().enumerate() {
            let (x, y) = coordinate(side, i, Scan::Diagonal);
            matrix[y * side + x] = value;
        }
        (matrix, scale.dc)
    }

    pub(super) fn component_qp(&self, c: usize, act: bool) -> i32 {
        let offset = 6 * i32::from(self.image.bit_depth - 8);
        let y = i32::from(self.qp.value);
        if c == 0 {
            let delta = if act { self.coding.act_offsets[0] } else { 0 };
            return (y + offset + i32::from(delta)).clamp(0, 51 + offset);
        }
        // Equations 8-285–288. ACT replaces the PPS and slice chroma
        // offsets. The current CU's adjustment still applies.
        let delta = if act {
            self.coding.act_offsets[c]
        } else {
            self.coding.chroma_offsets[c - 1]
        };
        let v = y + i32::from(delta) + i32::from(self.qp.chroma[c - 1]);
        chroma_qp(v.clamp(-offset, 57), self.image.chroma_format) + offset
    }

    pub(super) fn component(
        &mut self,
        c: &mut Cabac<'_>,
        block: ComponentBlock,
        coded: bool,
    ) -> Result<()> {
        if !coded {
            self.reconstruct(block, None, None);
            return Ok(());
        }
        let mut scratch = [0; 1024];
        let values = &mut scratch[..block.rect.width * block.rect.height];
        let transform = c.group(Syntax::F.residual_coding, block.plane, |c| {
            self.residual(c, block, values, false, false)
        })?;
        self.reconstruct(block, Some(values), transform.map(ResidualInput::Transform));
        Ok(())
    }

    // In 4:4:4, cross-component prediction and ACT share one transform
    // grid. Keep all three residuals local to this TU. Prediction must use
    // reconstructed neighbours, so commit before visiting the next TU.
    pub(super) fn joint_components(
        &mut self,
        c: &mut Cabac<'_>,
        block: ComponentBlock,
        coded: [bool; 3],
        act: bool,
        cross: bool,
    ) -> Result<()> {
        let count = block.rect.width * block.rect.height;
        let limit = if self.sps.range.extended_precision {
            1 << (self.image.bit_depth + 6).max(15)
        } else {
            1 << 15
        };
        let mut values = [[0; 1024]; 3];
        let mut inputs = [None, None, None];
        let observe = self
            .watch
            .as_ref()
            .is_some_and(|w| block.rect.contains(w.point));
        for plane in 0..3 {
            let scale = if plane != 0 && cross {
                let scale = c.cross_component_scale(plane - 1)?;
                (scale != 0).then_some(scale)
            } else {
                None
            };
            let transform = if coded[plane] {
                c.group(Syntax::F.residual_coding, plane, |c| {
                    self.residual(
                        c,
                        ComponentBlock { plane, ..block },
                        &mut values[plane][..count],
                        act,
                        scale.is_some(),
                    )
                })?
            } else {
                None
            };
            if let Some(s) = scale {
                // Equation 8-324. Always use luma before inverse ACT.
                let (luma, chroma) = values.split_at_mut(1);
                for (v, &y) in chroma[plane - 1][..count].iter_mut().zip(&luma[0]) {
                    if !(-limit..limit).contains(&y) || !(-limit..limit).contains(v) {
                        return Err(DecodeError::Invalid("cross-component residual range"));
                    }
                    *v += (i32::from(s) * y) >> 3;
                }
            }
            if observe {
                inputs[plane] = if act {
                    Some(ResidualInput::AdaptiveColour {
                        transform,
                        scale,
                        before: values[plane][..count].to_vec(),
                        bypass: block.bypass,
                    })
                } else if let Some(scale) = scale {
                    Some(ResidualInput::CrossComponent { scale, transform })
                } else {
                    transform.map(ResidualInput::Transform)
                };
            }
        }
        if act {
            inverse_colour(&mut values, count, limit, block.bypass);
        }
        for (plane, input) in inputs.into_iter().enumerate() {
            self.reconstruct(
                ComponentBlock { plane, ..block },
                Some(&values[plane][..count]),
                input,
            );
        }
        Ok(())
    }

    fn residual(
        &self,
        c: &mut Cabac<'_>,
        block: ComponentBlock,
        values: &mut [i32],
        act: bool,
        cross: bool,
    ) -> Result<Option<Transform>> {
        let ComponentBlock {
            rect,
            plane,
            mode,
            bypass,
        } = block;
        let n = rect.width;
        let log = n.ilog2();
        let chroma = usize::from(plane != 0);
        let intra = mode.is_some();
        let ext = self.sps.range;
        let skip = !bypass
            && self.pps.transform_skip_enabled_flag
            && log <= u32::from(self.pps.log2_max_transform_skip_block_size_minus2) + 2
            && c.transform_skip_flag(chroma)?;
        let direct = bypass || skip;
        let rdpcm = if direct && !intra && ext.explicit_rdpcm && c.explicit_rdpcm_flag(chroma)? {
            Some(c.explicit_rdpcm_dir_flag(chroma)?)
        } else if direct && ext.implicit_rdpcm && matches!(mode, Some(10 | 26)) {
            Some(mode == Some(26))
        } else {
            None
        };
        let kind = if bypass {
            TransformKind::Bypass
        } else if skip {
            TransformKind::Skip
        } else if n == 4 && plane == 0 && intra {
            TransformKind::Dst
        } else {
            TransformKind::Dct
        };
        let depth = u32::from(self.image.bit_depth);
        let extended_range = ext.extended_precision.then_some((depth + 6).max(15));
        let range = extended_range.unwrap_or(15);
        let limit = 1 << range;
        let grid = self.image.grid(plane);
        let scan = Scan::for_block(n, grid.x == 0 && grid.y == 0, mode);
        let entropy = Coding {
            scan,
            n,
            chroma: plane != 0,
            hide_sign: self.pps.sign_data_hiding_enabled_flag && !bypass && rdpcm.is_none(),
            skip_context: direct && ext.skip_context,
            rice_state: ext
                .persistent_rice
                .then_some(2 * usize::from(plane == 0) + usize::from(direct)),
            align_bypass: ext.bypass_alignment,
            extended_range,
        };
        let mut levels = [0; 1024];
        let levels = &mut levels[..n * n];
        entropy.decode(c, levels)?;
        if levels.iter().any(|v| !(-limit..limit).contains(v)) {
            return Err(DecodeError::Invalid("coefficient level out of range"));
        }
        let mut scaled = [0; 1024];
        let scaled = &mut scaled[..n * n];
        let qp = self.component_qp(plane, act);
        if bypass {
            values.copy_from_slice(levels);
        } else {
            let (matrix, dc) = self.scale_matrix(n, plane, !intra, skip);
            let factor = [40i64, 45, 51, 57, 64, 72][qp as usize % 6] << (qp / 6);
            let shift = depth + log + 10 - range;
            let side = n.min(8);
            let stride = n / side;
            for (i, (&v, target)) in levels.iter().zip(scaled.iter_mut()).enumerate() {
                if v == 0 {
                    continue;
                }
                let m = if n > 8 && i == 0 {
                    dc
                } else {
                    matrix[(i / n / stride) * side + i % n / stride]
                };
                let value = (i64::from(v) * factor * i64::from(m) + (1 << (shift - 1))) >> shift;
                *target = value.clamp(-i64::from(limit), i64::from(limit - 1)) as i32;
            }
            let shift = (20 - depth).max(if ext.extended_precision { 11 } else { 0 });
            if skip {
                for (dst, &v) in values.iter_mut().zip(scaled.iter()) {
                    *dst = (((i64::from(v) << (5 + log)) + (1 << (shift - 1))) >> shift) as i32;
                }
            } else {
                inverse(scaled, values, n, kind == TransformKind::Dst, limit, shift);
            }
        }
        let rotate = direct && intra && n == 4 && ext.skip_rotation;
        let observe = self
            .watch
            .as_ref()
            .is_some_and(|w| rect.contains(grid.point(w.point)));
        let modifies = rotate || rdpcm.is_some() || cross;
        let before = (observe && modifies).then(|| values.to_vec());
        if rotate {
            values.reverse();
        }
        if let Some(vertical) = rdpcm {
            for i in 0..values.len() {
                if vertical && i >= n {
                    values[i] += values[i - n];
                } else if !vertical && i % n != 0 {
                    values[i] += values[i - 1];
                }
            }
        }
        Ok(observe.then(|| Transform {
            kind,
            qp: (!bypass).then_some(qp),
            scan,
            scan_to_raster: scan.to_raster(n),
            levels: levels.to_vec(),
            dequantized: (!bypass).then(|| scaled.to_vec()),
            before_modification: before,
        }))
    }

    fn reconstruct(
        &mut self,
        block: ComponentBlock,
        values: Option<&[i32]>,
        input: Option<ResidualInput>,
    ) {
        let ComponentBlock {
            rect,
            plane,
            mode,
            bypass,
        } = block;
        let n = rect.width;
        if let Some(m) = mode {
            self.intra_predict(rect, plane, m, bypass);
        }
        let stride = self.image.stride(plane);
        let grid = self.image.grid(plane);
        let max = self.image.max();
        let pixels = &mut self.image.planes[plane];
        if let Some(w) = &mut self.watch
            && rect.contains(grid.point(w.point))
        {
            if let (Some(input), Some(residual)) = (input, values) {
                let mut predictor = Vec::with_capacity(n * n);
                for y in rect.y..rect.y + n {
                    let start = y * stride + rect.x;
                    predictor.extend_from_slice(&pixels[start..start + n]);
                }
                w.observer.residual(Residual::Applied {
                    c: plane,
                    rect,
                    input,
                    predictor: &predictor,
                    residual,
                });
            } else {
                w.observer.residual(Residual::Uncoded { c: plane, rect });
            }
        }
        if let Some(values) = values {
            for (y, row) in values.chunks_exact(n).enumerate() {
                let start = (rect.y + y) * stride + rect.x;
                for (sample, &residual) in pixels[start..start + n].iter_mut().zip(row) {
                    *sample = (i32::from(*sample) + residual).clamp(0, max) as u16;
                }
            }
        }
        self.map
            .fill(grid.luma(rect), |cell| cell.ready |= 1 << plane);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adaptive_colour_clips_before_lifting_and_preserves_odd_lossless_differences() {
        let mut input = [[0; 1024]; 3];
        for (plane, pair) in input
            .iter_mut()
            .zip([[9, 40_000], [-3, -50_000], [5, 40_000]])
        {
            plane[..2].copy_from_slice(&pair);
        }
        let mut reversible = input;
        inverse_colour(&mut reversible, 1, 32768, true);
        assert_eq!(reversible.each_ref().map(|p| p[0]), [8, 9, 14]);
        assert_eq!(
            reversible.each_ref().map(|p| p[1]),
            [40_000, -50_000, 40_000]
        );
        inverse_colour(&mut input, 2, 32768, false);
        assert_eq!(input.each_ref().map(|p| p[0]), [6, 7, 17]);
        assert_eq!(input.each_ref().map(|p| p[1]), [-1, 32_768, 98_302]);
    }

    #[test]
    fn full_width_extended_transform_preserves_both_accumulations() {
        // For output (0,0), all first-column basis weights are positive.
        // Saturate the first pass in both directions, then apply the
        // complete second dot product without an intermediate i32 wrap.
        let limit = 1 << 22;
        let scale: i64 = DCT.iter().map(|row| i64::from(row[0])).sum();
        for v in [-limit, limit - 1] {
            let mut output = [0; 1024];
            let sum = i64::from(v) * scale;
            assert!(i32::try_from(sum).is_err());
            inverse(&[v; 1024], &mut output, 32, false, limit, 11);
            assert_eq!(i64::from(output[0]), (sum + 1024) >> 11);
        }
    }

    #[test]
    fn inverse_integer_basis_and_clipping() {
        assert_eq!(DCT[1][..8], [90, 90, 88, 85, 82, 78, 73, 67]);
        assert_eq!(DCT[8][..4], [83, 36, -36, -83]);
        let mut coeff = [0; 16];
        coeff[0] = -8192;
        let mut out = [0; 16];
        inverse(&coeff, &mut out, 4, false, 32768, 12);
        assert_eq!(out, [-64; 16]);
        inverse(&coeff, &mut out, 4, true, 32768, 12);
        assert_eq!(out[0], -13);
        assert_eq!(out[15], -110);
    }
}
