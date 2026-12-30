//! H.266 V4 §§7.4.3.4–5, 7.4.8 and 8.3.2. Geometry retained in the DPB
//! is independent of pixel buffers and of subsequent parameter-set replacement.
use super::{VvcConfig, VvcPictureParameters, VvcPpsWindow};
use crate::{VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcPpsPrefix, VvcSpsPrefix};

/// Coded dimensions and inferred scaling offsets of one decoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcReferenceGeometry {
    size: [u32; 2],
    maximum: [u32; 2],
    offsets: [i64; 4],
    chroma: VvcChromaFormat,
    min_cb_log2: u8,
    ctu_log2: u8,
    subpictures: u16,
    resampling: bool,
}

/// RefPicScale and RprConstraintsActiveFlag for a particular RPL entry.
/// A unit ratio can still require RPR restrictions if the windows differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcReferenceScale {
    /// Horizontal ratio of reference to current scaling width, in Q14.
    pub x: u32,
    /// Vertical ratio of reference to current scaling height, in Q14.
    pub y: u32,
    /// The coded dimensions, any of the four offsets or subpicture count differ.
    pub constraints_active: bool,
    /// For equal coded and scaling window sizes, the offset added to
    /// motion-compensated coordinates in the reference picture (luma
    /// samples). The reference origin is relative to the current origin.
    pub translation: Option<[i32; 2]>,
}

impl VvcPpsWindow {
    pub(super) fn offsets(self) -> [u32; 4] {
        [
            self.pps_conf_win_left_offset,
            self.pps_conf_win_right_offset,
            self.pps_conf_win_top_offset,
            self.pps_conf_win_bottom_offset,
        ]
    }
}

impl VvcPpsPrefix {
    pub(super) fn full_size(&self, sps: &VvcSpsPrefix) -> bool {
        self.pps_pic_width_in_luma_samples == sps.sps_pic_width_max_in_luma_samples
            && self.pps_pic_height_in_luma_samples == sps.sps_pic_height_max_in_luma_samples
    }

    pub(super) fn inferred_offsets(&self, sps: &VvcSpsPrefix) -> [u32; 4] {
        if let Some(w) = sps.conformance_window
            && self.full_size(sps)
        {
            [
                w.sps_conf_win_left_offset,
                w.sps_conf_win_right_offset,
                w.sps_conf_win_top_offset,
                w.sps_conf_win_bottom_offset,
            ]
        } else {
            [0; 4]
        }
    }

    pub(super) fn cropped_size(
        &self,
        chroma: VvcChromaFormat,
        [l, r, t, b]: [u32; 4],
    ) -> (u32, u32) {
        let (x, y) = chroma.units();
        (
            self.pps_pic_width_in_luma_samples - x * (l + r),
            self.pps_pic_height_in_luma_samples - y * (t + b),
        )
    }
}

impl VvcPictureParameters {
    pub(crate) fn conformance_offsets(&self, sps: &VvcSpsPrefix) -> [u32; 4] {
        self.conformance_window
            .map_or_else(|| self.prefix.inferred_offsets(sps), VvcPpsWindow::offsets)
    }
}

impl VvcConfig {
    /// Snapshot the seven RPR parameters and the sequence limits they use.
    pub fn reference_geometry(&self) -> VvcReferenceGeometry {
        let p = self.picture();
        let s = self.sequence();
        let offsets = match [
            p.pps_scaling_win_left_offset,
            p.pps_scaling_win_right_offset,
            p.pps_scaling_win_top_offset,
            p.pps_scaling_win_bottom_offset,
        ] {
            [Some(l), Some(r), Some(t), Some(b)] => [l, r, t, b],
            _ => p.conformance_offsets(&s.prefix).map(i64::from),
        };
        VvcReferenceGeometry {
            size: [
                p.prefix.pps_pic_width_in_luma_samples,
                p.prefix.pps_pic_height_in_luma_samples,
            ],
            maximum: [
                s.prefix.sps_pic_width_max_in_luma_samples,
                s.prefix.sps_pic_height_max_in_luma_samples,
            ],
            offsets,
            chroma: s.prefix.sps_chroma_format_idc,
            min_cb_log2: s.sps_log2_min_luma_coding_block_size_minus2 + 2,
            ctu_log2: s.prefix.sps_log2_ctu_size_minus5 + 5,
            subpictures: s.subpictures.as_ref().map_or(1, |v| v.regions.len() as u16),
            resampling: s.prefix.sps_ref_pic_resampling_enabled_flag,
        }
    }
}

impl VvcReferenceGeometry {
    /// Left and top of the scaling window in luma samples (§8.5.6.3.1).
    #[cfg(feature = "decode")]
    pub(crate) fn scaling_origin(self) -> [i64; 2] {
        let (sx, sy) = self.chroma.units();
        [
            self.offsets[0] * i64::from(sx),
            self.offsets[2] * i64::from(sy),
        ]
    }

    /// Coded picture width and height in luma samples before cropping or scaling.
    pub fn coded_size(self) -> (u32, u32) {
        (self.size[0], self.size[1])
    }

    /// CurrPicScalWinWidthL and CurrPicScalWinHeightL (Eqs. 73–74).
    pub fn window_size(self) -> [u64; 2] {
        let [l, r, t, b] = self.offsets;
        let (x, y) = self.chroma.units();
        // The PPS parser checks both individual and combined signed offsets.
        // Each scaled extent is in 1..=16 * the corresponding u32 dimension.
        [
            (i64::from(self.size[0]) - i64::from(x) * (l + r)) as u64,
            (i64::from(self.size[1]) - i64::from(y) * (t + b)) as u64,
        ]
    }

    fn constraints_active(self, reference: Self) -> bool {
        self.size != reference.size
            || self.offsets != reference.offsets
            || self.subpictures != reference.subpictures
    }

    /// §7.4.8 also requires equal CTU sizes for temporal motion prediction.
    pub fn collocated_compatible(self, reference: Self) -> bool {
        !self.constraints_active(reference) && self.ctu_log2 == reference.ctu_log2
    }

    /// Validate a resolved reference and compute both Q14 scaling ratios.
    /// `self` is the current picture. Missing inactive entries have no geometry.
    pub fn reference_scale(
        self,
        reference: Self,
        active: bool,
    ) -> VvcCodecResult<VvcReferenceScale> {
        let constraints_active = self.constraints_active(reference);
        if active && constraints_active && !self.resampling {
            return Err(VvcCodecError::picture(
                "active reference requires disabled resampling",
            ));
        }
        let current = self.window_size();
        let other = reference.window_size();
        let min_size = (1u32 << self.min_cb_log2).max(8);
        let mut scale = [0; 2];
        for i in 0..2 {
            let (c, r) = (current[i], other[i]);
            // §7.4.3.5. A scaling window may be much wider than the picture.
            if c * 2 < r
                || c > r * 8
                || u128::from(c) * u128::from(self.maximum[i])
                    < u128::from(r) * u128::from(self.size[i] - min_size)
            {
                return Err(VvcCodecError::picture(
                    "reference scaling window exceeds RPR limits",
                ));
            }
            scale[i] = (((r << 14) + (c >> 1)) / c) as u32;
        }
        // §8.5.6.3.1 (904)–(921). Exact unity scaling preserves both
        // fractional phases. A rounded Q14 ratio alone cannot prove that
        // the two windows and coded extents have matching sizes.
        let translation = if self.size == reference.size
            && self.subpictures == reference.subpictures
            && self.chroma == reference.chroma
            && current == other
        {
            let (sw, sh) = self.chroma.units();
            let x = (reference.offsets[0] - self.offsets[0]) * i64::from(sw);
            let y = (reference.offsets[2] - self.offsets[2]) * i64::from(sh);
            i32::try_from(x)
                .ok()
                .zip(i32::try_from(y).ok())
                .map(|(x, y)| [x, y])
        } else {
            None
        };
        Ok(VvcReferenceScale {
            x: scale[0],
            y: scale[1],
            constraints_active,
            translation,
        })
    }
}
