//! Dequantization and reconstruction (section 7.12): the coefficients read are scaled by the quantizer (and
//! quantizer matrix), inverse transformed and added to the prediction.

use crate::decode::consts::*;
use crate::decode::tables::{
    AC_QLOOKUP, DC_QLOOKUP, QM_OFFSET, QUANTIZER_MATRIX, TX_HEIGHT_LOG2, TX_WIDTH_LOG2,
};
use crate::decode::tile::TileDecoder;
use crate::decode::transform::inverse_transform_2d;

pub fn dc_q(bit_depth: u32, b: i32) -> i32 {
    DC_QLOOKUP[((bit_depth - 8) >> 1) as usize][b.clamp(0, 255) as usize]
}

pub fn ac_q(bit_depth: u32, b: i32) -> i32 {
    AC_QLOOKUP[((bit_depth - 8) >> 1) as usize][b.clamp(0, 255) as usize]
}

impl TileDecoder<'_> {
    fn dc_quant(&self, plane: usize) -> i32 {
        let q = self
            .hdr
            .qindex(false, self.b.segment_id, self.current_q_index);
        let delta = match plane {
            0 => self.hdr.delta_q_y_dc,
            1 => self.hdr.delta_q_u_dc,
            _ => self.hdr.delta_q_v_dc,
        };
        dc_q(self.bit_depth, q + delta)
    }

    fn ac_quant(&self, plane: usize) -> i32 {
        let q = self
            .hdr
            .qindex(false, self.b.segment_id, self.current_q_index);
        let delta = match plane {
            0 => 0,
            1 => self.hdr.delta_q_u_ac,
            _ => self.hdr.delta_q_v_ac,
        };
        ac_q(self.bit_depth, q + delta)
    }

    /// `reconstruct`.
    pub fn reconstruct(&mut self, plane: usize, x: usize, y: usize, tx_sz: u8) {
        let dq_denom: i64 = match tx_sz {
            TX_32X32 | TX_16X32 | TX_32X16 | TX_16X64 | TX_64X16 => 2,
            TX_64X64 | TX_32X64 | TX_64X32 => 4,
            _ => 1,
        };
        let log2w = u32::from(TX_WIDTH_LOG2[usize::from(tx_sz)]);
        let log2h = u32::from(TX_HEIGHT_LOG2[usize::from(tx_sz)]);
        let w = 1usize << log2w;
        let h = 1usize << log2h;
        let tw = w.min(32);
        let th = h.min(32);
        let tx_type = self.plane_tx_type;
        let flip_ud = matches!(
            tx_type,
            FLIPADST_DCT | FLIPADST_ADST | V_FLIPADST | FLIPADST_FLIPADST
        );
        let flip_lr = matches!(
            tx_type,
            DCT_FLIPADST | ADST_FLIPADST | H_FLIPADST | FLIPADST_FLIPADST
        );
        let dc = i64::from(self.dc_quant(plane));
        let ac = i64::from(self.ac_quant(plane));
        let qm_level = usize::from(self.hdr.seg_qm_level[plane][self.b.segment_id]);
        let use_qm = self.hdr.using_qmatrix && tx_type < IDTX && qm_level < 15;
        let qm_base = usize::from(QM_OFFSET[usize::from(tx_sz)]);
        let max = (1i64 << (7 + self.bit_depth)) - 1;
        let min = -(1i64 << (7 + self.bit_depth));
        let mut coeffs = std::mem::take(&mut self.scratch.coeffs);
        let mut residual = std::mem::take(&mut self.scratch.residual);
        coeffs[..w * h].fill(0);
        for i in 0..th {
            for j in 0..tw {
                let qv = self.quant[i * tw + j];
                if qv == 0 {
                    continue;
                }
                let q = if i == 0 && j == 0 { dc } else { ac };
                let q2 = if use_qm {
                    let m = i64::from(
                        QUANTIZER_MATRIX[qm_level][usize::from(plane > 0)][qm_base + i * tw + j],
                    );
                    (q * m + 16) >> 5
                } else {
                    q
                };
                let dq = i64::from(qv) * q2;
                let mag = (dq.abs() & 0xff_ffff) / dq_denom;
                let dq2 = if dq < 0 { -mag } else { mag };
                coeffs[i * w + j] = dq2.clamp(min, max) as i32;
            }
        }
        inverse_transform_2d(
            &coeffs,
            &mut residual,
            tx_sz,
            tx_type,
            self.b.lossless,
            self.bit_depth,
        );
        let pmax = (1i32 << self.bit_depth) - 1;
        let mut samples = self.f.inspection.as_mut().and_then(|i| i.samples.as_mut());
        let p = &mut self.f.cur.planes[plane];
        let stride = p.stride;
        for i in 0..h {
            let yy = if flip_ud { h - i - 1 } else { i };
            let row = (y + yy) * stride + x;
            if y + yy >= p.height {
                continue;
            }
            for j in 0..w {
                let xx = if flip_lr { w - j - 1 } else { j };
                if x + xx >= p.width {
                    continue;
                }
                if let Some(s) = &mut samples {
                    // Coefficients are in transform order, including the implied
                    // zero bands. Residuals follow the output flips exactly.
                    let cell = &mut s.cells[plane][row + xx];
                    if yy < th && xx < tw {
                        cell.level = self.quant[yy * tw + xx];
                    }
                    cell.dequantized = coeffs[yy * w + xx];
                    cell.residual = residual[i * w + j];
                }
                let s = &mut p.data[row + xx];
                *s = (i32::from(*s) + residual[i * w + j]).clamp(0, pmax) as u16;
            }
        }
        self.scratch.coeffs = coeffs;
        self.scratch.residual = residual;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantizers_come_from_the_lookup_for_the_bit_depth() {
        assert_eq!(dc_q(8, 0), 4);
        assert_eq!(dc_q(8, 255), 1336);
        assert_eq!(dc_q(8, 300), 1336);
        assert_eq!(dc_q(10, -5), 4);
        assert_eq!(ac_q(8, 255), 1828);
        assert_eq!(ac_q(10, 255), 7312);
    }
}
