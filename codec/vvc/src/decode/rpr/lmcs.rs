//! H.266 V4 §§8.7.5.3 and 8.8.2. The active APS supplies the
//! picture mapping and the chroma scale for each aligned region.
use super::{DecodeError, Rect, ResidualAps, Result, backend};
use oxideav_h266::{
    coding_tree::TreeType,
    ctu::CtuWalker,
    leaf_cu::{CuPredMode, LeafCuInfo},
    lmcs::{LMCS_NUM_BINS, LmcsData, LmcsDerived},
    picture_header::PictureHeader,
    reconstruct::PicturePlane,
    slice_header::SliceType,
};

pub(in crate::decode) struct Mapping {
    pub(super) map: LmcsDerived,
    data: LmcsData,
    pub(super) chroma: bool,
}

impl Mapping {
    pub(in crate::decode) fn derive(
        aps: ResidualAps<'_>,
        ph: &PictureHeader,
        bit_depth: u32,
    ) -> Result<Option<Self>> {
        aps.lmcs
            .map(|data| {
                Ok(Self {
                    map: data.derive(bit_depth).map_err(backend)?,
                    data: *data,
                    chroma: ph.ph_chroma_residual_scale_flag,
                })
            })
            .transpose()
    }

    fn bin(&self, value: u32) -> usize {
        self.map.idx_y_inv(
            value,
            self.data.lmcs_min_bin_idx,
            self.data.lmcs_max_bin_idx(),
        )
    }

    // §8.8.2.2. Only the slice containing this sample determines
    // whether its luma is in the mapped domain.
    pub(in crate::decode) fn inverse_luma(&self, luma: &mut PicturePlane, rect: Rect) {
        for y in rect.y..rect.y + rect.height {
            let start = y as usize * luma.stride + rect.x as usize;
            for sample in &mut luma.samples[start..start + rect.width as usize] {
                let v = u32::from(*sample);
                *sample = self.map.inverse_map_luma_sample(v, self.bin(v)) as u16;
            }
        }
    }

    // §8.7.5.3 (1215)–(1218). Picture-wide RPR and full-height
    // columns share the same neighbour rule, with different left edges.
    pub(super) fn chroma_bin(
        &self,
        luma: &PicturePlane,
        size: u32,
        [x, y]: [u32; 2],
        left: u32,
    ) -> usize {
        let left_available = x > left;
        let count = size * (u32::from(left_available) + u32::from(y > 0));
        let (x, y) = (x as usize, y as usize);
        let mut sum = 0u32;
        for i in 0..size as usize {
            if left_available {
                sum += u32::from(luma.samples[(y + i).min(luma.height - 1) * luma.stride + x - 1]);
            }
            if y != 0 {
                sum += u32::from(luma.samples[(y - 1) * luma.stride + (x + i).min(luma.width - 1)]);
            }
        }
        let avg = (sum + (count >> 1))
            .checked_div(count)
            .unwrap_or(1 << (luma.bit_depth - 1));
        self.bin(avg)
    }

    pub(in crate::decode) fn column(&self, rect: Rect) -> Option<ColumnScale<'_>> {
        self.chroma.then_some(ColumnScale {
            mapping: self,
            left: rect.x,
            row: None,
            bins: [None; 4],
            active: None,
        })
    }

    // The backend accepts a mapping instead of a scalar at its leaf
    // entry. Restricted to Intra, it only consumes the chroma scale.
    // Select the exact codeword at the last bin, so the §8.8.2.3
    // clamped index is constant for *every* possible neighbour average.
    // The original APS still owns all forward and inverse luma samples.
    fn scale_view(&self, bin: usize) -> Result<LmcsData> {
        const LAST: usize = LMCS_NUM_BINS - 1;
        let mut view = LmcsData {
            lmcs_min_bin_idx: LAST as u8,
            lmcs_delta_cw_prec_minus1: self.data.lmcs_delta_cw_prec_minus1,
            ..LmcsData::default()
        };
        if self.map.lmcs_cw[bin] != 0 {
            view.lmcs_delta_abs_cw[LAST] = self.data.lmcs_delta_abs_cw[bin];
            view.lmcs_delta_sign_cw_flag[LAST] = self.data.lmcs_delta_sign_cw_flag[bin];
            view.lmcs_delta_abs_crs = self.data.lmcs_delta_abs_crs;
            view.lmcs_delta_sign_crs_flag = self.data.lmcs_delta_sign_crs_flag;
        }
        let check = view.derive(self.map.bit_depth).map_err(backend)?;
        if check.chroma_var_scale(LAST) != self.map.chroma_var_scale(bin)
            || [0, (1 << self.map.bit_depth) - 1]
                .into_iter()
                .any(|v| check.idx_y_inv(v, view.lmcs_min_bin_idx, view.lmcs_max_bin_idx()) != LAST)
        {
            return Err(DecodeError::Unsupported("intra LMCS chroma scale"));
        }
        Ok(view)
    }
}

// Exactly one 128-sample column. Each CTU covers at most four
// 64x64 alignment points. Their owners are the original luma CUs,
// including when reconstruction dispatches several TBs per CU.
pub(in crate::decode) struct ColumnScale<'a> {
    mapping: &'a Mapping,
    left: u32,
    row: Option<u32>,
    bins: [Option<usize>; 4],
    active: Option<usize>,
}

const REGION: u32 = 64;

impl ColumnScale<'_> {
    pub(in crate::decode) fn record(&mut self, cu: &LeafCuInfo, luma: &PicturePlane) -> Result<()> {
        if cu.pred_mode != CuPredMode::Intra {
            return Err(DecodeError::Unsupported("non-intra LMCS column"));
        }
        let row = cu.y0 / (2 * REGION);
        if self.row != Some(row) {
            self.bins = [None; 4];
            self.active = None;
            self.row = Some(row);
        }
        if cu.tree != TreeType::DualTreeChroma {
            for y in cu.y0.div_ceil(REGION)..(cu.y0 + cu.cb_height).div_ceil(REGION) {
                for x in cu.x0.div_ceil(REGION)..(cu.x0 + cu.cb_width).div_ceil(REGION) {
                    let slot = &mut self.bins[((y % 2) * 2 + x % 2) as usize];
                    if slot.is_some() {
                        return Err(DecodeError::InconsistentPicture);
                    }
                    *slot = Some(
                        self.mapping
                            .chroma_bin(luma, REGION, [cu.x0, cu.y0], self.left),
                    );
                }
            }
        }
        Ok(())
    }

    pub(in crate::decode) fn bind(
        &mut self,
        walker: &mut CtuWalker<'_, '_>,
        tu: &LeafCuInfo,
    ) -> Result<()> {
        if !walker.slice_header().sh_lmcs_used_flag
            || walker.slice_header().sh_slice_type != SliceType::I
            || walker.layout().ctb_size_y != 2 * REGION
        {
            return Err(DecodeError::InconsistentPicture);
        }
        if tu.tree != TreeType::DualTreeLuma {
            let index = ((tu.y0 / REGION % 2) * 2 + tu.x0 / REGION % 2) as usize;
            let bin = self.bins[index].ok_or(DecodeError::InconsistentPicture)?;
            if self.active != Some(bin) {
                walker
                    .set_lmcs(&self.mapping.scale_view(bin)?, true)
                    .map_err(backend)?;
                self.active = Some(bin);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_codewords_preserve_the_real_scale_for_every_neighbour_average() {
        for depth in [8, 10] {
            let mut data = LmcsData {
                lmcs_min_bin_idx: 1,
                lmcs_delta_max_bin_idx: 1,
                lmcs_delta_cw_prec_minus1: 2,
                lmcs_delta_abs_crs: 3,
                lmcs_delta_sign_crs_flag: true,
                ..LmcsData::default()
            };
            data.lmcs_delta_abs_cw[7] = 2;
            data.lmcs_delta_sign_cw_flag[7] = true;
            data.lmcs_delta_abs_cw[8] = 5;
            let mut mapping = Mapping {
                data,
                map: data.derive(depth).unwrap(),
                chroma: true,
            };
            for bin in 0..LMCS_NUM_BINS {
                let view = mapping.scale_view(bin).unwrap();
                let lookup = view.derive(depth).unwrap();
                for average in 0..1 << depth {
                    let actual =
                        lookup.idx_y_inv(average, view.lmcs_min_bin_idx, view.lmcs_max_bin_idx());
                    assert_eq!(
                        lookup.chroma_var_scale(actual),
                        mapping.map.chroma_var_scale(bin)
                    );
                }
            }
            // Fail closed if the local projection can no longer express
            // the authoritative coefficient, even in an otherwise valid APS.
            mapping.map.chroma_scale_coeff[8] += 1;
            assert!(matches!(
                mapping.scale_view(8),
                Err(DecodeError::Unsupported(_))
            ));
        }
    }
}
