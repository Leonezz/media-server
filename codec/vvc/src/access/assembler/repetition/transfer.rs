//! H.274 §8.12.2. ATC is a decoding-order recommendation. It does not
//! replace the transfer characteristics coded in, or inferred for, the VUI.
use super::{MAX_AU_TARGETS, Target};
use crate::{VvcAccessUnitAssembler, VvcCodecError, VvcCodecResult, VvcLayerId};
use bytes::Bytes;
use codec_h26x::VvcAlternativeTransfer;
use std::{collections::HashMap, sync::Arc};
use wire_codec::WireCodecError;

const LAYERS: usize = VvcLayerId::MAX_ASSIGNED as usize + 1;
type Values = [Option<VvcAlternativeTransfer>; LAYERS];

/// Only the small whole-picture interpretation travels with an AU.
/// Validation tables and any extension bytes stay in the assembler.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::access) struct Active {
    values: Option<Arc<Values>>,
    partial: u64,
}

impl Active {
    pub(in crate::access) fn colour_volume_status(
        &self,
        layer: VvcLayerId,
        base: crate::access::VvcColourVolumeStatus,
    ) -> crate::access::VvcColourVolumeStatus {
        base.with_transfer(self.get(layer), self.partial & super::bit(layer) != 0)
    }

    pub(in crate::access) fn get(&self, layer: VvcLayerId) -> Option<VvcAlternativeTransfer> {
        self.values.as_ref()?[usize::from(layer.get())]
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.values
            .as_ref()
            .map_or(0, |_| size_of::<Values>() + 2 * size_of::<usize>())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    value: VvcAlternativeTransfer,
    extension: Option<usize>,
}

#[derive(Clone, Default)]
struct Table {
    scopes: HashMap<u8, Target<Identity>>,
    count: usize,
    // Most declarations are a single code byte. Intern only actual
    // extensions, once per distinct payload, independently of fan-out.
    extensions: HashMap<Bytes, (usize, u64)>,
    retained: usize,
    next: usize,
}

impl Table {
    fn intern(&mut self, raw: Bytes, layers: u64) -> VvcCodecResult<usize> {
        if let Some((index, mask)) = self.extensions.get_mut(&raw) {
            *mask |= layers;
            return Ok(*index);
        }
        let max = VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES;
        let value = self.retained.saturating_add(raw.len());
        if value > max {
            return Err(WireCodecError::LengthOverflow { value, max }.into());
        }
        let index = self.next;
        self.next = index
            .checked_add(1)
            .ok_or_else(|| VvcCodecError::picture("ATC payload index overflow"))?;
        self.retained = value;
        self.extensions
            .insert(Bytes::copy_from_slice(&raw), (index, layers));
        Ok(index)
    }
}

#[derive(Clone, Default)]
pub(super) struct History {
    // Only a proven IRAP CLVSS rules out a later first declaration.
    blocked: u64,
    seen: u64,
    table: Option<Arc<Table>>,
    pub(super) active: Active,
}

impl History {
    pub(super) fn finish(&mut self, first_irap: u64) {
        self.blocked |= first_irap & !self.seen;
    }

    pub(super) fn end(&mut self, layers: u64) {
        self.blocked &= !layers;
        let removed = self.seen & layers;
        if removed == 0 {
            return;
        }
        self.seen &= !layers;
        if self.seen == 0 {
            self.active = Active::default();
            self.table = None;
            return;
        }
        let table = Arc::make_mut(self.table.as_mut().expect("active transfer history"));
        table.scopes.retain(|&layer, scope| {
            if layers & (1 << layer) != 0 {
                table.count -= scope.len();
                if let Some(values) = self.active.values.as_mut() {
                    Arc::make_mut(values)[usize::from(layer)] = None;
                }
                false
            } else {
                true
            }
        });
        self.active.partial &= !layers;
        if self.active.partial == self.seen {
            self.active.values = None;
        }
        table.extensions.retain(|raw, (_, mask)| {
            *mask &= !layers;
            if *mask == 0 {
                table.retained -= raw.len();
                false
            } else {
                true
            }
        });
    }

    fn mismatch() -> VvcCodecError {
        VvcCodecError::picture(
            "different alternative transfer characteristics for the same CLVS target",
        )
    }

    pub(super) fn observe(
        &mut self,
        mut layers: u64,
        whole: u64,
        ids: &[u16],
        value: VvcAlternativeTransfer,
        extended: Option<Bytes>,
    ) -> VvcCodecResult<()> {
        if layers & self.blocked != 0 {
            return Err(VvcCodecError::picture(
                "alternative transfer characteristics missing on initial IRAP",
            ));
        }
        if layers == 0 {
            return Ok(());
        }
        // The common repeated, one-byte ATC does not copy the validation
        // table, even if the declaration is narrowed to a subpicture.
        if extended.is_none()
            && layers & (self.seen & !self.active.partial) == layers
            && let Some(table) = &self.table
            && table.extensions.is_empty()
        {
            let active = self.active.values.as_ref().expect("whole transfer");
            while layers != 0 {
                let index = layers.trailing_zeros() as usize;
                if active[index] != Some(value) {
                    return Err(Self::mismatch());
                }
                layers &= layers - 1;
            }
            return Ok(());
        }
        let table = Arc::make_mut(self.table.get_or_insert_with(Default::default));
        let extension = extended.map(|raw| table.intern(raw, layers)).transpose()?;
        let identity = Identity { value, extension };
        self.active.partial |= layers & !self.seen;
        self.seen |= layers;
        while layers != 0 {
            let layer = layers.trailing_zeros() as u8;
            layers &= layers - 1;
            let mask = 1u64 << layer;
            let scope = table
                .scopes
                .entry(layer)
                .or_insert_with(|| Target::Parts(HashMap::new()));
            table.count -= scope.len();
            if !scope.accepts(if mask & whole != 0 { &[] } else { ids }, identity) {
                return Err(Self::mismatch());
            }
            table.count += scope.len();
            if table.count > MAX_AU_TARGETS {
                return Err(WireCodecError::LengthOverflow {
                    value: table.count,
                    max: MAX_AU_TARGETS,
                }
                .into());
            }
            if whole & self.active.partial & mask != 0 {
                let values = self
                    .active
                    .values
                    .get_or_insert_with(|| Arc::new([None; LAYERS]));
                Arc::make_mut(values)[usize::from(layer)] = Some(value);
                self.active.partial &= !mask;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::cicp::CicpTransferCharacteristics::Pq;

    const PQ: VvcAlternativeTransfer = VvcAlternativeTransfer {
        preferred_transfer_characteristics: Pq,
    };

    #[test]
    fn one_extended_payload_charges_once_until_the_last_clvs_ends() {
        let mut history = History::default();
        let raw = Bytes::from_static(&[16, 0x80]);
        for layers in [3, 1, 2] {
            history
                .observe(layers, layers, &[], PQ, Some(raw.clone()))
                .unwrap();
        }
        history.finish(7);
        let first = history.clone();
        assert_eq!(first.table.as_ref().unwrap().retained, raw.len());
        history.end(1);
        assert!(history.active.get(VvcLayerId::BASE).is_none());
        assert_eq!(history.table.as_ref().unwrap().retained, raw.len());
        history.observe(1, 1, &[], PQ, None).unwrap();
        history.end(2);
        assert_eq!(history.table.as_ref().unwrap().retained, 0);
        assert!(history.observe(4, 4, &[], PQ, None).is_err());
        history.end(4);
        history.observe(4, 4, &[], PQ, None).unwrap();
        let mut repeat = history.clone();
        repeat.observe(5, 0, &[3], PQ, None).unwrap();
        assert!(Arc::ptr_eq(
            repeat.table.as_ref().unwrap(),
            history.table.as_ref().unwrap()
        ));
        assert_eq!(first.active.get(VvcLayerId::BASE), Some(PQ));
        let mut table = Table {
            retained: VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES - raw.len(),
            ..Table::default()
        };
        assert!(table.intern(raw, 1).is_ok());
        assert!(table.intern(Bytes::from_static(&[16, 0x40]), 2).is_err());
    }

    #[test]
    fn subpicture_ids_cannot_grow_across_aus_without_bound() {
        let mut history = History::default();
        // Many small, disjoint updates. Revisiting an existing ID is free.
        for base in (0..=u16::MAX).step_by(256) {
            let ids: Vec<_> = (base..=base + 255).collect();
            history.observe(1, 0, &ids, PQ, None).unwrap();
        }
        history.observe(1, 0, &[0], PQ, None).unwrap();
        assert!(history.observe(2, 2, &[], PQ, None).is_err());
    }
}
