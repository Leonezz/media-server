//! H.266 V4 §§7.4.3.3–6. Layer ID, VPS index and direct-reference
//! index have different domains. Keep the mapping in the codec.
use super::VvcVideoParameters;
use crate::{VvcCodecError, VvcCodecResult, VvcLayerId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcDirectReference {
    pub layer_id: VvcLayerId,
    /// Exclusive ordinary temporal limit. Zero still permits IRAP and GDR
    /// pictures with ph_recovery_poc_cnt equal to zero (§8.3.2).
    pub max_tid_plus1: u8,
}

pub(super) fn bit(layer: VvcLayerId) -> u64 {
    1u64 << layer.get()
}

/// Layer-local part of a VPS. The two masks use physical nuh_layer_id bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LayerRules {
    pub id: VvcLayerId,
    pub direct: Box<[VvcDirectReference]>,
    pub dependencies: u64,
    sources: u64,
}

impl LayerRules {
    pub fn single(id: VvcLayerId) -> Self {
        Self {
            id,
            direct: Box::new([]),
            dependencies: 0,
            sources: bit(id),
        }
    }

    pub fn independent(&self) -> bool {
        self.direct.is_empty()
    }

    pub fn permits(&self, source: VvcLayerId) -> bool {
        self.sources & bit(source) != 0
    }

    pub fn allows_aps(&self, source: VvcLayerId, tid: u8) -> bool {
        self.permits(source)
            && self.direct.iter().all(|edge| {
                edge.layer_id != source || edge.max_tid_plus1 == 0 || tid < edge.max_tid_plus1
            })
    }

    pub fn validate(&self, sps: VvcLayerId, pps: VvcLayerId, inter: bool) -> VvcCodecResult<()> {
        if !self.permits(sps) || !self.permits(pps) || (self.independent() && self.id != sps) {
            return Err(VvcCodecError::picture(
                "parameter sets outside referencing layer's OLSs",
            ));
        }
        if self.independent() && inter {
            return Err(VvcCodecError::picture(
                "inter-layer prediction in independent layer",
            ));
        }
        Ok(())
    }
}

impl VvcVideoParameters {
    pub(super) fn layer_rules(&self, id: VvcLayerId) -> VvcCodecResult<LayerRules> {
        let index = (0..=self.additional_layers.len())
            .find(|&i| self.layer_id(i) == Some(id))
            .ok_or_else(|| VvcCodecError::picture("picture layer absent from VPS"))?;
        // Eq. (28). Iteration order determines DirectRefLayerIdx. Include
        // transitive dependencies only in the POC inheritance mask.
        let mut dependencies = [0u64; VvcLayerId::MAX_ASSIGNED as usize + 1];
        let mut direct = Vec::new();
        for (i, layer) in self.additional_layers[..index].iter().enumerate() {
            for (j, reference) in layer.references.iter().enumerate() {
                if reference.vps_direct_ref_layer_flag {
                    let layer_id = self.layer_id(j).expect("earlier VPS layer");
                    dependencies[i + 1] |= bit(layer_id) | dependencies[j];
                    if i + 1 == index {
                        direct.push(VvcDirectReference {
                            layer_id,
                            max_tid_plus1: reference
                                .vps_max_tid_il_ref_pics_plus1
                                .unwrap_or(self.prefix.vps_max_sublayers_minus1 + 1),
                        });
                    }
                }
            }
        }
        // A lower parameter-set layer must be included in *every* OLS
        // containing the VCL layer, including OLSs other than the target.
        let mut sources = bit(id);
        for j in 0..index {
            if self
                .output_layer_sets
                .iter()
                .all(|ols| ols.sublayers[index].is_none() || ols.sublayers[j].is_some())
            {
                sources |= bit(self.layer_id(j).expect("earlier VPS layer"));
            }
        }
        Ok(LayerRules {
            id,
            direct: direct.into_boxed_slice(),
            dependencies: dependencies[index],
            sources,
        })
    }
}
