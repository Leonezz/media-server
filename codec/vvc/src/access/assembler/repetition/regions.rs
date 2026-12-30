//! H.274 §8.18.2, H.266 §D.12.7. Format is a CVS property. Each
//! explicit box is relative to the cropped picture of its own target.
use super::{bit, masks};
use crate::{
    VvcCodecError, VvcCodecResult,
    access::{VvcConfig, splitter::PhysicalPu},
};
use codec_h26x::{VvcRegionFormat, VvcRegionSummary};

pub(super) fn cropped_grid(config: &VvcConfig) -> (u32, u32) {
    let (x, y) = config.sequence().prefix.sps_chroma_format_idc.units();
    (config.width() / x, config.height() / y)
}

/// D.2.2 already requires identical contents for overlapping targets.
/// Store at most one bound per whole-layer target, in source order.
#[derive(Default)]
pub(in crate::access) struct RegionBounds {
    checked: u64,
    bounds: Vec<Bound>,
}

struct Bound {
    layers: u64,
    source: usize,
    minimum: (u32, u32),
}

impl RegionBounds {
    pub(super) fn observe(
        &mut self,
        format: &mut Option<VvcRegionFormat>,
        summary: VvcRegionSummary,
        whole: u64,
        source: usize,
    ) -> VvcCodecResult<()> {
        // An individual layer restart or ar_cancel_flag does not end the CVS.
        if *format.get_or_insert(summary.format) != summary.format {
            return Err(VvcCodecError::picture(
                "different annotated region formats in one CVS",
            ));
        }
        let layers = whole & !self.checked;
        self.checked |= whole;
        if layers != 0 && summary.minimum_size != (0, 0) {
            self.bounds.push(Bound {
                layers,
                source,
                minimum: summary.minimum_size,
            });
        }
        Ok(())
    }

    pub(in crate::access) fn check_single(
        &self,
        config: &VvcConfig,
    ) -> Result<(), (usize, VvcCodecError)> {
        if self.bounds.is_empty() {
            return Ok(());
        }
        let grid = cropped_grid(config);
        self.check(|layer| Ok((bit(config.layer_id()) == 1u64 << layer).then_some(grid)))
    }

    pub(in crate::access) fn check_physical(
        &self,
        pictures: &mut [PhysicalPu],
    ) -> Result<(), (usize, VvcCodecError)> {
        // Released the immutable timing borrow. Reuse the same lazy PPS
        // window as OMI, including the snapshot taken before a redefinition.
        self.check(|layer| masks::cropped_grid(pictures, layer))
    }

    fn check(
        &self,
        mut grid: impl FnMut(u8) -> VvcCodecResult<Option<(u32, u32)>>,
    ) -> Result<(), (usize, VvcCodecError)> {
        for bound in &self.bounds {
            let mut layers = bound.layers;
            while layers != 0 {
                let layer = layers.trailing_zeros() as u8;
                layers &= layers - 1;
                // An absent layer supplies no active picture for this check.
                if let Some((w, h)) = grid(layer).map_err(|error| (bound.source, error))?
                    && (bound.minimum.0 > w || bound.minimum.1 > h)
                {
                    return Err((
                        bound.source,
                        VvcCodecError::picture("annotated region exceeds the cropped picture"),
                    ));
                }
            }
        }
        Ok(())
    }
}
