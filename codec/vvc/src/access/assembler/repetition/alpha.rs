//! H.274 §§8.19.2 and 8.23.2. The ACI target is a layer. An SDI
//! association uses an index into the SDI table, not a layer identifier.
use super::SdiBinding;
use crate::{
    VvcLayerId,
    access::{VvcConfig, splitter::PhysicalPu},
};
use codec_h26x::{VvcAuxiliaryId, VvcLayerRole, VvcScalabilityDimensionInfo, VvcSdiLayer};

fn primary_ids<'a>(
    sdi: &'a VvcScalabilityDimensionInfo,
    alpha: &'a VvcSdiLayer,
) -> impl Iterator<Item = u8> + 'a {
    alpha
        .sdi_associated_primary_layer_idx
        .iter()
        .map(|&index| sdi.layers[usize::from(index)].sdi_layer_id)
}

impl SdiBinding {
    /// Do not treat a repeated ID with conflicting roles or different
    /// primary sets as identifying an alpha sample plane.
    pub(in crate::access) fn alpha_primaries(&self, layer: VvcLayerId) -> u64 {
        let Some(sdi) = &self.value else { return 0 };
        let mut known = None;
        for alpha in sdi.layers.iter().filter(|l| l.sdi_layer_id == layer.get()) {
            if alpha.auxiliary_id() != VvcAuxiliaryId::Alpha {
                return 0;
            }
            let links = primary_ids(sdi, alpha).fold(0u64, |bits, id| bits | (1 << id));
            if *known.get_or_insert(links) != links {
                return 0;
            }
        }
        let Some(links) = known else { return 0 };
        if sdi.layers.iter().any(|l| {
            links & (1 << l.sdi_layer_id) != 0 && l.auxiliary_id() != VvcAuxiliaryId::Primary
        }) {
            return 0;
        }
        links
    }
}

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
// once per AU with alpha evidence. A declaration can arrive later in
// decoding order and apply to an already queued picture.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AlphaDepths([u64; 8]);

impl AlphaDepths {
    fn bind(sdi: &VvcScalabilityDimensionInfo, depths: [u8; 64]) -> Self {
        let mut peers = [0u64; 64];
        let mut alphas = 0u64;
        let mut repeated = 0u64;
        for alpha in sdi
            .layers
            .iter()
            .filter(|a| a.auxiliary_id() == VvcAuxiliaryId::Alpha)
        {
            let a = alpha.sdi_layer_id;
            repeated |= alphas & (1 << a);
            alphas |= 1 << a;
            for primary in primary_ids(sdi, alpha) {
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
            let own = 1u64 << id;
            if known & own == 0 || depths[id] == 0 {
                continue;
            }
            // An Alpha applies to *each* explicitly associated primary
            // (§8.19.2). In reverse, ACI cannot select among multiple
            // candidate Alpha layers, including absent or extracted ones.
            let others = if alphas & own != 0 {
                if repeated & own == 0 {
                    links & known
                } else {
                    0
                }
            } else if links & known == 0 {
                continue;
            } else if links.is_power_of_two() {
                links & !repeated
            } else {
                0
            };
            let mut checked = own | others;
            while checked != 0 {
                let depth = depths[checked.trailing_zeros() as usize];
                checked &= checked - 1;
                if depth != 0 {
                    for (minus8, mask) in mismatch.iter_mut().enumerate() {
                        if depth != 8 + minus8 as u8 {
                            *mask |= own;
                        }
                    }
                }
            }
        }
        Self(mismatch)
    }

    /// Retain only this picture's eight impossibility bits in the DPB.
    pub(super) fn conflicts(&self, layer: VvcLayerId) -> u8 {
        let target = 1u64 << layer.get();
        self.0.iter().enumerate().fold(0, |bits, (i, mask)| {
            bits | (u8::from(mask & target != 0) << i)
        })
    }

    pub(super) fn contradicts(&self, layers: u64, minus8: u8) -> bool {
        self.0[usize::from(minus8)] & layers != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_explicit_primaries_bind_an_alpha_even_if_only_one_disagrees() {
        let layer = |id, role, indices| VvcSdiLayer {
            sdi_layer_id: id,
            sdi_view_id_val: None,
            sdi_aux_id: Some(role),
            sdi_associated_primary_layer_idx: indices,
        };
        let sdi = VvcScalabilityDimensionInfo {
            sdi_max_layers_minus1: 2,
            sdi_view_id_len_minus1: None,
            layers: [
                layer(3, VvcAuxiliaryId::Alpha, Box::new([1, 2])),
                layer(0, VvcAuxiliaryId::Primary, Box::default()),
                layer(5, VvcAuxiliaryId::Primary, Box::default()),
            ]
            .into(),
        };
        let mut depths = [0; 64];
        depths[0] = 10;
        depths[3] = 10;
        let alpha = crate::VvcLayerId::try_from(3).unwrap();
        for depth in [0, 10, 12, 16] {
            depths[5] = depth;
            let table = AlphaDepths::bind(&sdi, depths);
            assert_eq!(table.contradicts(1 << 3, 2), depth > 10);
            assert_eq!(table.conflicts(alpha), if depth > 10 { 0xff } else { 0xfb });
            assert!(!table.contradicts(1, 2));
            assert!(table.contradicts(1, 4));
        }
    }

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
