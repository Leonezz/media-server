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

/// The scratch slice belongs to one transform unit. Luma writes it after
/// RDPCM and before clipping. Cb and Cr only ever borrow that same slice.
pub(super) enum CrossComponent<'a> {
    Off,
    Store(&'a mut [i32]),
    Predict { scale: i8, luma: &'a [i32] },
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
    let mut temp = [0; 1024];
    let temp = &mut temp[..n * n];
    let basis = |k: usize| -> &[i32] { if dst { &DST[k] } else { &DCT[k * 32 / n][..n] } };
    for (k, row) in input.chunks_exact(n).enumerate() {
        let coeff = basis(k);
        for (x, &v) in row.iter().enumerate() {
            if v != 0 {
                for (y, &weight) in coeff.iter().enumerate() {
                    temp[y * n + x] += v * weight;
                }
            }
        }
    }
    for (row, out) in temp.chunks_exact(n).zip(output.chunks_exact_mut(n)) {
        out.fill(round);
        for (k, &v) in row.iter().enumerate() {
            let value = ((v + 64) >> 7).clamp(-limit, limit - 1);
            if value != 0 {
                for (dst, &weight) in out.iter_mut().zip(basis(k)) {
                    *dst += value * weight;
                }
            }
        }
        for v in out {
            *v >>= shift;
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

    fn component_qp(&self, c: usize) -> i32 {
        let offset = 6 * i32::from(self.image.bit_depth - 8);
        let y = i32::from(self.qp.value);
        if c == 0 {
            return y + offset;
        }
        let v = y + i32::from(self.coding.chroma_offsets[c - 1]) + i32::from(self.qp.chroma[c - 1]);
        chroma_qp(v.clamp(-offset, 57), self.image.chroma_format) + offset
    }

    pub(super) fn component(
        &mut self,
        c: &mut Cabac<'_>,
        block: ComponentBlock,
        coded: bool,
        cross: CrossComponent<'_>,
    ) -> Result<()> {
        let ComponentBlock {
            rect,
            plane,
            mode,
            bypass,
        } = block;
        if let Some(m) = mode {
            self.intra_predict(rect, plane, m, bypass);
        }
        if coded {
            c.group(Syntax::F.residual_coding, plane, |c| {
                self.residual(c, block, cross)
            })?;
        } else if matches!(cross, CrossComponent::Predict { .. }) {
            let mut values = [0; 1024];
            self.add_residual(block, &mut values[..rect.width * rect.height], None, cross)?;
        } else if let Some(w) = &mut self.watch
            && rect.contains(self.image.grid(plane).point(w.point))
        {
            w.observer.residual(Residual::Uncoded { c: plane, rect });
        }
        let luma = self.image.grid(plane).luma(rect);
        self.map.fill(luma, |cell| cell.ready |= 1 << plane);
        Ok(())
    }

    fn residual(
        &mut self,
        c: &mut Cabac<'_>,
        block: ComponentBlock,
        cross: CrossComponent<'_>,
    ) -> Result<()> {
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
        let mut values = [0; 1024];
        let values = &mut values[..n * n];
        let qp = self.component_qp(plane);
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
                    *dst = ((v << (5 + log)) + (1 << (shift - 1))) >> shift;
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
        let modifies = rotate || rdpcm.is_some() || matches!(cross, CrossComponent::Predict { .. });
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
        let transform = observe.then(|| Transform {
            kind,
            qp: (!bypass).then_some(qp),
            scan,
            scan_to_raster: scan.to_raster(n),
            levels,
            dequantized: (!bypass).then_some(scaled),
            before_modification: before.as_deref(),
        });
        self.add_residual(block, values, transform, cross)
    }

    fn add_residual(
        &mut self,
        block: ComponentBlock,
        values: &mut [i32],
        transform: Option<Transform<'_>>,
        cross: CrossComponent<'_>,
    ) -> Result<()> {
        let ComponentBlock { rect, plane, .. } = block;
        let n = rect.width;
        let scale = match cross {
            CrossComponent::Off => None,
            CrossComponent::Store(luma) => {
                luma.copy_from_slice(values);
                None
            }
            CrossComponent::Predict { scale, luma } => {
                // Equation 8-324. The SPS gate requires equal depths.
                let range = if self.sps.range.extended_precision {
                    (self.image.bit_depth + 6).max(15)
                } else {
                    15
                };
                let limit = 1 << range;
                for (value, &y) in values.iter_mut().zip(luma) {
                    if !(-limit..limit).contains(&y) || !(-limit..limit).contains(value) {
                        return Err(DecodeError::Invalid("cross-component residual range"));
                    }
                    *value += (i32::from(scale) * y) >> 3;
                }
                Some(scale)
            }
        };
        let stride = self.image.stride(plane);
        let grid = self.image.grid(plane);
        let max = self.image.max();
        let pixels = &mut self.image.planes[plane];
        let input = match scale {
            Some(scale) => Some(ResidualInput::CrossComponent { scale, transform }),
            None => transform.map(ResidualInput::Transform),
        };
        if let Some(w) = &mut self.watch
            && let Some(input) = input
            && rect.contains(grid.point(w.point))
        {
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
                residual: values,
            });
        }
        for (y, row) in values.chunks_exact(n).enumerate() {
            let start = (rect.y + y) * stride + rect.x;
            for (sample, &residual) in pixels[start..start + n].iter_mut().zip(row) {
                *sample = (i32::from(*sample) + residual).clamp(0, max) as u16;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
