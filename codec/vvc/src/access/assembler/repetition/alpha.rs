//! H.274 §§8.19.2 and 8.23.2. The ACI target is a layer. An SDI
//! association uses an index into the SDI table, not a layer identifier.
use crate::access::{VvcConfig, splitter::PhysicalPu};
use codec_h26x::{VvcAuxiliaryId, VvcLayerRole, VvcScalabilityDimensionInfo};

/// Evidence available while checking declarations. A standalone list of
/// NALs supplied for projection does not establish the active SPS.
pub(in crate::access) enum ActivePictures<'a> {
    Single(&'a VvcConfig),
    Physical(&'a mut [PhysicalPu]),
    Unbound,
}

impl ActivePictures<'_> {
    pub(super) fn physical(&mut self) -> &mut [PhysicalPu] {
        match self {
            Self::Physical(pus) => pus,
            Self::Single(_) | Self::Unbound => &mut [],
        }
    }

    pub(super) fn alpha_depths(&self, sdi: &VvcScalabilityDimensionInfo) -> AlphaDepths {
        // Snapshots taken at actual VCL activation. A later PU can already
        // have replaced a parameter set when the AU is delimited.
        let mut depths = [0; 64];
        match self {
            Self::Physical(pus) => {
                for pu in pus.iter() {
                    depths[usize::from(pu.layer.get())] = pu.mask.sample_format().1;
                }
            }
            Self::Single(config) => {
                if let Some(format) = config.sequence().prefix.sample_format {
                    depths[usize::from(config.layer_id().get())] = format.sps_bitdepth_minus8 + 8;
                }
            }
            Self::Unbound => {}
        }
        AlphaDepths::bind(sdi, depths)
    }
}

// One layer mask per u(3) alpha_channel_bit_depth_minus8. Built only
// on the first effective ACI. Repetitions use a single mask intersection.
pub(super) struct AlphaDepths([u64; 8]);

impl AlphaDepths {
    fn bind(sdi: &VvcScalabilityDimensionInfo, depths: [u8; 64]) -> Self {
        let mut peers = [0u64; 64];
        for alpha in sdi
            .layers
            .iter()
            .filter(|a| a.auxiliary_id() == VvcAuxiliaryId::Alpha)
        {
            let a = alpha.sdi_layer_id;
            for &index in &alpha.sdi_associated_primary_layer_idx {
                let primary = sdi.layers[usize::from(index)].sdi_layer_id;
                peers[usize::from(a)] |= 1 << primary;
                peers[usize::from(primary)] |= 1 << a;
            }
        }
        let mut known = 0u64;
        for (id, &links) in peers.iter().enumerate() {
            if links != 0
                && matches!(
                    sdi.layer_role(id as u8),
                    VvcLayerRole::Known(VvcAuxiliaryId::Alpha | VvcAuxiliaryId::Primary)
                )
            {
                known |= 1 << id;
            }
        }
        let mut mismatch = [0; 8];
        for (id, links) in peers.into_iter().enumerate() {
            if known & (1 << id) == 0 || depths[id] == 0 {
                continue;
            }
            if links & known == 0
                && sdi.layer_role(id as u8) == VvcLayerRole::Known(VvcAuxiliaryId::Primary)
            {
                // No unambiguous Alpha declaration refers to this primary.
                continue;
            }
            // ACI has no selector among multiple possible counterparts.
            // Count candidates in the full SDI, even if some are absent
            // from this AU or were dropped by OLS extraction.
            let other = if links.is_power_of_two() && links & known != 0 {
                depths[links.trailing_zeros() as usize]
            } else {
                0
            };
            for (minus8, mask) in mismatch.iter_mut().enumerate() {
                let depth = 8 + minus8 as u8;
                if depth != depths[id] || other != 0 && depth != other {
                    *mask |= 1u64 << id;
                }
            }
        }
        Self(mismatch)
    }

    pub(super) fn contradicts(&self, layers: u64, minus8: u8) -> bool {
        self.0[usize::from(minus8)] & layers != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_h26x::VvcSdiLayer;

    #[test]
    fn the_other_depth_is_binding_only_when_its_identity_is_proven() {
        let sdi = |ids: &[u8]| VvcScalabilityDimensionInfo {
            sdi_max_layers_minus1: ids.len() as u8 - 1,
            sdi_view_id_len_minus1: None,
            layers: ids
                .iter()
                .map(|&id| VvcSdiLayer {
                    sdi_layer_id: id,
                    sdi_view_id_val: None,
                    sdi_aux_id: Some(if id == 0 {
                        VvcAuxiliaryId::Primary
                    } else {
                        VvcAuxiliaryId::Alpha
                    }),
                    sdi_associated_primary_layer_idx: if id == 0 {
                        Box::default()
                    } else {
                        Box::new([0])
                    },
                })
                .collect(),
        };
        let mut depths = [0; 64];
        depths[0] = 10;
        depths[3] = 12;
        let sole = AlphaDepths::bind(&sdi(&[0, 3]), depths);
        assert!(sole.contradicts(1, 2));
        assert!(sole.contradicts(1 << 3, 4));
        for depth in [0, 10] {
            depths[5] = depth;
            let two = AlphaDepths::bind(&sdi(&[0, 3, 5]), depths);
            assert!(!two.contradicts(1, 2));
            assert!(two.contradicts(1, 4));
            assert!(two.contradicts(1 << 3, 4));
            assert!(!two.contradicts(1 << 5, 2));
        }
    }
}
