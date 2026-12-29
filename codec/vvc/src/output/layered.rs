//! Output order for a selected OLS (§§7.4.2.4, 8.1, 8.3 and C.5.2).
use std::collections::HashMap;

use super::{
    Boundary, Dpb, Input, Order, Sequence, VvcAssemblyPosition, VvcCodecError, VvcCodecResult,
    VvcOrderSignal, VvcOutputBatch, VvcPendingOutput, advance, sequence::Limits,
};
use crate::{VvcLayerId, access::VvcLayeredAccessUnit};

/// The transition for one picture unit, in decoding order within its AU.
/// An earlier PU in this AU can be named by `batch.before` or by an ILRP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcPictureOutputBatch<T> {
    pub id: T,
    pub layer_id: VvcLayerId,
    /// `batch.reset` denotes a CLVSS for this layer. The AU itself supplies
    /// the CVSS boundary through `VvcLayeredAccessUnit::starts_cvs`.
    pub batch: VvcOutputBatch<T>,
    /// Real, usable pictures in decoding order across the OLS and their
    /// long-term flags immediately after this PU, before the next PU.
    pub retained_references: Vec<(T, bool)>,
}

/// One tracker per assembler and selected OLS. Each layer owns its own
/// refresh and POC history. All pictures compete for the same DPB capacity.
#[derive(Debug, Clone)]
pub struct VvcLayeredOutputOrder<T> {
    position: Option<VvcAssemblyPosition>,
    layers: HashMap<VvcLayerId, Sequence>,
    dpb: Dpb<T>,
    ended: bool,
}

impl<T> Default for VvcLayeredOutputOrder<T> {
    fn default() -> Self {
        Self {
            position: None,
            layers: HashMap::new(),
            dpb: Dpb::default(),
            ended: false,
        }
    }
}

impl<T> VvcLayeredOutputOrder<T> {
    /// Retire the old selection after its final complete AU.
    pub fn into_pending_output(self) -> VvcPendingOutput<T> {
        self.dpb.into_pending_output()
    }

    /// The first PU of the next CVSS decides on the previous pictures.
    /// The decision is published only if the whole AU succeeds.
    pub fn from_pending_output(pending: VvcPendingOutput<T>) -> Self {
        Self {
            dpb: pending.0,
            ..Self::default()
        }
    }

    /// Invalidate all layers and pending displays after an input gap.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

impl<T: Copy + Eq> VvcLayeredOutputOrder<T> {
    /// Reference state after the last successfully committed AU.
    pub fn retained_references(&self) -> impl Iterator<Item = (T, bool)> + '_ {
        self.dpb.retained_references()
    }

    /// Supply one stable, stream-unique ID per PU, in `au.pictures()` order.
    /// An error or discontinuity invalidates all state. No partial outputs
    /// escape if a later PU fails. Only EOB can drain the last pending PUs.
    pub fn observe_au<S>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        ids: &[T],
    ) -> VvcCodecResult<Vec<VvcPictureOutputBatch<T>>> {
        self.observe_au_tracked(au, ids, |_, _| {})
    }

    /// As [Self::observe_au], with the picture ID and the original
    /// SEI for a field pairing or dependent RAP failure. A nested SEI
    /// can be carried by a different PU in that AU.
    pub fn observe_au_tracked<S>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        ids: &[T],
        at: impl FnOnce(T, VvcOrderSignal),
    ) -> VvcCodecResult<Vec<VvcPictureOutputBatch<T>>> {
        if self.position.as_ref().is_some_and(|p| !au.follows(p)) {
            self.reset();
        }
        match self.advance_au(au, ids) {
            Ok(batches) => {
                self.position = Some(au.position());
                Ok(batches)
            }
            Err(error) => {
                self.reset();
                Err(error.report(at))
            }
        }
    }

    fn advance_au<S>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        ids: &[T],
    ) -> super::OutputResult<T, Vec<VvcPictureOutputBatch<T>>> {
        if self.ended {
            return Err(VvcCodecError::picture("picture after EOB").into());
        }
        if ids.is_empty()
            || ids.len() != au.pictures().len()
            || ids
                .iter()
                .enumerate()
                .any(|(i, id)| ids[..i].contains(id) || self.dpb.contains_id(*id))
        {
            return Err(VvcCodecError::picture("expected a distinct ID for each PU").into());
        }
        if au.starts_cvs() {
            self.layers.clear();
        } else if self.position.is_none() {
            return Err(VvcCodecError::picture("missing initial CVSS AU").into());
        }

        let limits = Limits::from(au.dpb_parameters());
        let geometry = au.mask_geometry();
        let mut batches = Vec::with_capacity(ids.len());
        let mut seen = 0u64;
        let mut poc = None;
        for (i, (pu, &id)) in au.pictures().zip(ids).enumerate() {
            let layer = pu.layer_id();
            let bit = 1u64 << layer.get();
            // §7.4.2.4.3 requires strictly increasing layer IDs.
            if layer.is_reserved()
                || seen >> layer.get() != 0
                || poc.replace(pu.poc()).is_some_and(|p| p != pu.poc())
            {
                return Err(VvcCodecError::picture("inconsistent VVC access unit").into());
            }
            let mut state = self.layers.remove(&layer);
            if (au.starts_cvs() && !pu.starts_clvs()) || (!au.starts_cvs() && state.is_none()) {
                return Err(VvcCodecError::picture("layer missing from CVSS AU").into());
            }
            let boundary = Boundary::of(pu.units());
            if boundary == Boundary::EndOfBitstream {
                if i + 1 != ids.len() {
                    return Err(VvcCodecError::picture("picture after EOB").into());
                }
                self.ended = true;
            }
            let raps = pu.coded_picture().dependent_raps();
            let input = Input {
                layer,
                masks: au.mask_input(layer, &geometry),
                constrained_rasl: pu.coded_picture().constrained_rasl(),
                field: pu.coded_picture().field(),
                raps,
                // The current layer was removed above. Only an EDRAP
                // can consume another slot in the shared history budget.
                other_edraps: if raps.iter().any(|r| r.extended.is_some()) {
                    self.layers.values().map(|s| s.edraps.len()).sum()
                } else {
                    0
                },
                tid: pu.temporal_id(),
                config: pu.config(),
                ph: pu.picture_header(),
                slices: pu.slices(),
                boundary,
                order: Order::Layered {
                    poc: pu.poc(),
                    clvss: pu.starts_clvs(),
                    output_layer: pu.is_output_layer(),
                    first_in_cvs: au.starts_cvs() && i == 0,
                    limits,
                },
            };
            let batch = advance(&mut state, &mut self.dpb, &input, id, |index| {
                if pu.is_independent_layer() {
                    return None;
                }
                let direct = pu.direct_reference(index)?;
                // A matching POC in an older AU cannot stand in for a
                // missing lower layer in the current AU.
                (seen & (1u64 << direct.layer_id.get()) != 0).then_some(direct)
            })?;
            self.layers.insert(layer, state.expect("committed layer"));
            seen |= bit;
            batches.push(VvcPictureOutputBatch {
                id,
                layer_id: layer,
                batch,
                retained_references: self.dpb.retained_references().collect(),
            });
        }
        Ok(batches)
    }
}
