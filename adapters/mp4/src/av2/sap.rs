//! AV2-ISOBMFF §3.3.6. Identifiers apply to every sample, including an
//! explicit zero assignment. A match does not imply random access.

use codec_av2::{obu::GLOBAL_XLAYER_ID, ops::Av2OperatingPointScope};
use mp4_formats::boxes::{Av2LayerIdentifier, Av2OperatingPointIdentifier, Av2SapTarget};

use crate::inventory::{SampleSapGroup, SampleSapGroups, SapGroupError};

impl SampleSapGroups {
    /// With no assembled TU, check only the mapping, description indices and
    /// identifier syntax. Missing context cannot prove a layer absent.
    pub fn validate_av2(
        &self,
        scope: Option<&Av2OperatingPointScope<'_>>,
    ) -> Result<(), SapGroupError> {
        let available = scope.map(SapScope::new);
        for group in self.iter() {
            group?.check_av2(available.as_ref())?;
        }
        Ok(())
    }
}

impl SampleSapGroup {
    pub(crate) fn check_av2(
        self,
        scope: Option<&SapScope>,
    ) -> Result<Option<Av2SapTarget>, SapGroupError> {
        let (Some((box_type, index)), Some(parameter)) = (self.mapping, self.parameter) else {
            return Ok(Some(Av2SapTarget::AllLayers));
        };
        let fault = |reason| SapGroupError {
            box_type,
            index,
            reason,
        };
        let target = parameter
            .av2_target()
            .map_err(|_| fault("invalid AV2 SAP identifier"))?;
        if let (Some(scope), Some(target)) = (scope, target) {
            scope.check(target).map_err(fault)?;
        }
        Ok(target)
    }
}

// A single TU or the common targets of a complete output prefix. Fold
// wildcards *before* intersection: different M layers in consecutive TUs
// may both satisfy (X, all M), even if no individual M survives.
pub(crate) struct SapScope {
    layers: [u8; GLOBAL_XLAYER_ID as usize + 1],
    any_m: u32,
    points: Vec<((u8, u8), u8)>,
}

impl SapScope {
    pub(crate) fn new(scope: &Av2OperatingPointScope<'_>) -> Self {
        let mut layers = [0; GLOBAL_XLAYER_ID as usize + 1];
        let mut any_m = 0;
        for x in 0..GLOBAL_XLAYER_ID {
            let mask = scope.mlayer_mask(x);
            if mask != 0 {
                layers[x as usize] = mask;
                layers[GLOBAL_XLAYER_ID as usize] |= mask;
                any_m |= 1 << x;
            }
        }
        if any_m != 0 {
            any_m |= 1 << GLOBAL_XLAYER_ID;
        }
        Self {
            layers,
            any_m,
            points: scope.point_counts().collect(),
        }
    }

    pub(crate) fn intersect(&mut self, previous: &Self) {
        self.any_m &= previous.any_m;
        for (current, prior) in self.layers.iter_mut().zip(previous.layers) {
            *current &= prior;
        }
        self.points.retain_mut(|(key, count)| {
            *count = (*count).min(previous.point_count(*key));
            *count != 0
        });
    }

    fn point_count(&self, key: (u8, u8)) -> u8 {
        self.points
            .binary_search_by_key(&key, |p| p.0)
            .map_or(0, |i| self.points[i].1)
    }

    pub(crate) fn check(&self, target: Av2SapTarget) -> Result<(), &'static str> {
        match target {
            Av2SapTarget::AllLayers => (),
            Av2SapTarget::Layer(id) => {
                let x = id.xlayer_id();
                let present = if id.mlayer_id() == Av2LayerIdentifier::ALL_MLAYERS {
                    self.any_m & (1 << x) != 0
                } else {
                    self.layers[x as usize] & (1 << id.mlayer_id()) != 0
                };
                if !present {
                    return Err("AV2 SAP target layer is absent from the sample");
                }
            }
            Av2SapTarget::OperatingPoint(id) => {
                // Global and local OPS namespaces are independent (§6.10.1).
                // A point may be active while selecting no frames in this TU.
                let count = self.point_count((id.xlayer_id(), id.ops_id()));
                if count == 0
                    || (id.op_index() != Av2OperatingPointIdentifier::ALL_POINTS
                        && id.op_index() >= count)
                {
                    return Err("AV2 SAP operating point is not active for the sample");
                }
            }
        }
        Ok(())
    }
}
