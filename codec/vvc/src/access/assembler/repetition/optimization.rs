//! H.274 §8.31.2 and H.266 D.12.14. PicQuant belongs to the
//! affected picture, even when the SEI belongs to an older AU.
use super::super::Picture;
use super::{PictureTargets, bit, masks};
use crate::{VvcCodecError, VvcLayerId, access::splitter::PhysicalPu};
use codec_h26x::{VvcDisplayUpdate, VvcEncoderOptimizationInfo};

type Update = VvcDisplayUpdate<VvcEncoderOptimizationInfo>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct OptimizationInput {
    pub local: Option<(usize, u32, Option<Update>)>,
    pub source_picture_indicated: bool,
    pub partial_persistent: bool,
    pub pic_quant: i32,
    min_quant: i32,
    grid: (u32, u32),
}

fn check_grid(grid: (u32, u32), info: &VvcEncoderOptimizationInfo) -> Result<(), &'static str> {
    if info.original_size() == Some(grid) {
        return Err("EOI original dimensions equal the cropped picture");
    }
    Ok(())
}

impl OptimizationInput {
    pub(crate) fn check(&self, info: &VvcEncoderOptimizationInfo) -> Result<(), &'static str> {
        check_grid(self.grid, info)?;
        // The flag is absent for zero (unspecified) and for all other methods.
        if let (Some(delta), Some(outside)) = (
            info.eoi_quant_threshold_delta,
            info.eoi_pic_quant_object_flag,
        ) {
            let delta = i32::from(delta);
            if outside && self.pic_quant + delta > 63
                || !outside && self.pic_quant - delta < self.min_quant
            {
                return Err("EOI quantization threshold outside picture QP range");
            }
        }
        Ok(())
    }
}

impl PictureTargets {
    pub(super) fn optimization_input(&self, picture: &Picture) -> OptimizationInput {
        let config = &picture.config;
        let layer = config.layer_id();
        let pps = config.picture();
        // The PH and SH parsers enforce the mutually exclusive presence
        // and range of these deltas before a picture can be assembled.
        let delta = if pps.pps_qp_delta_info_in_ph_flag == Some(true) {
            picture.picture_header().ph_qp_delta
        } else {
            picture.slices[0].controls.sh_qp_delta
        }
        .expect("assembled picture QP delta");
        let format = config.sequence().prefix.sample_format.expect("bound SPS");
        OptimizationInput {
            local: self.optimization.local(layer),
            source_picture_indicated: self.source_pictures & bit(layer) != 0,
            partial_persistent: self.partial_persistent & bit(layer) != 0,
            pic_quant: 26 + pps.pps_init_qp_minus26 + delta,
            min_quant: -6 * i32::from(format.sps_bitdepth_minus8),
            grid: (config.width(), config.height()),
        }
    }

    /// A local declaration applies to the current picture. Validate
    /// even a hidden picture, without committing it as output history.
    pub(in crate::access::assembler) fn check_optimization(
        &self,
        picture: &Picture,
    ) -> Result<(), (usize, VvcCodecError)> {
        if self.optimization.whole & bit(picture.config.layer_id()) == 0 {
            return Ok(());
        }
        let input = self.optimization_input(picture);
        if let Some((index, _, Some(Update::Signalled(info)))) = input.local {
            input
                .check(&info)
                .map_err(|reason| (index, VvcCodecError::picture(reason)))?;
        }
        Ok(())
    }

    /// The splitter knows each active PPS window but has no resolved
    /// slice QP. Check the grid here before C.6 removes any target.
    pub(in crate::access) fn check_optimization_physical(
        &self,
        pictures: &mut [PhysicalPu],
    ) -> Result<(), (usize, VvcCodecError)> {
        let mut layers = self.optimization.whole;
        while layers != 0 {
            let id = layers.trailing_zeros() as u8;
            layers &= layers - 1;
            let layer = VvcLayerId::try_from(id).expect("VCL layer");
            let Some((source, Update::Signalled(info))) = self.optimization.record(layer) else {
                continue;
            };
            if info.original_size().is_some()
                && let Some(grid) =
                    masks::projection_grid(pictures, id).map_err(|e| (source.raw, e))?
            {
                check_grid(grid.size, &info)
                    .map_err(|reason| (source.raw, VvcCodecError::picture(reason)))?;
            }
        }
        Ok(())
    }
}
