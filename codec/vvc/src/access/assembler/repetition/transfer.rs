//! H.274 §§8.6, 8.9, 8.10, 8.12, 8.13, 8.15, 8.27 and 8.35. One CLVS budget
//! covers intersecting targets. Compare complete payloads except when
//! the CLVS invariant is only the frame packing self-containment flags
//! or the projection type, including across cancellation.
use super::{
    MAX_AU_TARGETS, Target,
    lighting::{Declaration, Values as Lighting},
};
use crate::{VvcAccessUnitAssembler, VvcCodecError, VvcCodecResult, VvcLayerId};
use bytes::Bytes;
use codec_h26x::{VvcAlternativeTransfer, VvcShutterInterval, VvcTextPurpose};
use std::{collections::HashMap, sync::Arc};
use wire_codec::WireCodecError;

const LAYERS: usize = VvcLayerId::MAX_ASSIGNED as usize + 1;
type Values<T> = [Option<T>; LAYERS];

/// Only the small whole-picture interpretation travels with an AU.
/// Validation tables and any extension bytes stay in the assembler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::access) struct Active<T> {
    values: Option<Arc<Values<T>>>,
    partial: u64,
}

impl<T> Default for Active<T> {
    fn default() -> Self {
        Self {
            values: None,
            partial: 0,
        }
    }
}

impl Active<VvcAlternativeTransfer> {
    pub(in crate::access) fn colour_volume_status(
        &self,
        layer: VvcLayerId,
        base: crate::access::VvcColourVolumeStatus,
    ) -> crate::access::VvcColourVolumeStatus {
        base.with_transfer(self.get(layer), self.partial & super::bit(layer) != 0)
    }
}

impl<T: Copy> Active<T> {
    pub(in crate::access) fn get(&self, layer: VvcLayerId) -> Option<T> {
        self.values.as_ref()?[usize::from(layer.get())]
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.values
            .as_ref()
            .map_or(0, |_| size_of::<Values<T>>() + 2 * size_of::<usize>())
    }
    fn set(&mut self, layer: u8, whole: bool, value: T) {
        let i = usize::from(layer);
        if whole {
            let values = self.values.get_or_insert_with(|| Arc::new([None; LAYERS]));
            Arc::make_mut(values)[i] = Some(value);
            self.partial &= !(1 << layer);
        } else if self.values.as_ref().is_none_or(|v| v[i].is_none()) {
            self.partial |= 1 << layer;
        }
    }

    fn end(&mut self, layers: u64, seen: u64) {
        self.partial &= !layers;
        if self.partial == seen {
            self.values = None;
        } else if let Some(values) = self.values.as_mut() {
            let values = Arc::make_mut(values);
            for (i, value) in values.iter_mut().enumerate() {
                if layers & (1 << i) != 0 {
                    *value = None;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Text(VvcTextPurpose, u16),
    Transfer,
    Shutter,
    Mastering,
    Content,
    Ambient,
    Packing,
    Projection,
}

pub(super) enum Update {
    Text(VvcTextPurpose, u16, Bytes),
    Transfer(VvcAlternativeTransfer, Option<Bytes>),
    Shutter(VvcShutterInterval, Bytes),
    Light(Declaration, Bytes),
    Packing([bool; 2]),
    Projection(super::omni::Projection),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Identity {
    Transfer(VvcAlternativeTransfer),
    Payload(usize),
    Packing([bool; 2]),
    Projection(super::omni::Projection),
}

#[derive(Clone, Default)]
struct Table {
    scopes: HashMap<(Kind, u8), Target<Identity>>,
    count: usize,
    // An ATC with no extension fits in its parsed code. SII is never
    // byte-aligned, so compare the final extension and alignment bits too.
    payloads: HashMap<Bytes, (usize, u64)>,
    retained: usize,
    next: usize,
}

impl Table {
    fn intern(&mut self, raw: Bytes, layers: u64) -> VvcCodecResult<usize> {
        if let Some((index, mask)) = self.payloads.get_mut(&raw) {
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
            .ok_or_else(|| VvcCodecError::picture("CLVS SEI payload index overflow"))?;
        self.retained = value;
        self.payloads
            .insert(Bytes::copy_from_slice(&raw), (index, layers));
        Ok(index)
    }
}

#[derive(Clone, Default)]
struct Presence {
    blocked: u64,
    seen: u64,
}

impl Presence {
    fn check(&mut self, layers: u64, missing: &'static str) -> VvcCodecResult<&mut u64> {
        if layers & self.blocked != 0 {
            return Err(VvcCodecError::picture(missing));
        }
        Ok(&mut self.seen)
    }

    fn end<T: Copy>(&mut self, layers: u64, active: &mut Active<T>) {
        self.blocked &= !layers;
        if self.seen & layers != 0 {
            self.seen &= !layers;
            active.end(layers, self.seen);
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct History {
    atc: Presence,
    sii: Presence,
    mdcv: Presence,
    clli: Presence,
    ave: Presence,
    pub(super) lighting: Lighting,
    packing: u64,
    projection: Presence,
    text: u64,
    text_initial_known: u64,
    table: Option<Arc<Table>>,
    pub(super) active: Active<VvcAlternativeTransfer>,
    pub(super) shutter: Active<VvcShutterInterval>,
}

impl History {
    pub(super) fn finish(&mut self, first_irap: u64, first_picture: u64) {
        self.text_initial_known |= first_picture;
        self.atc.blocked |= first_irap & !self.atc.seen;
        self.projection.blocked |= first_picture & !self.projection.seen;
        self.sii.blocked |= first_picture & !self.sii.seen;
        self.mdcv.blocked |= first_picture & !self.mdcv.seen;
        self.ave.blocked |= first_irap & !self.ave.seen;
        // §8.10.2 permits first CLLI at any point in the CLVS.
    }

    fn seen(&self) -> u64 {
        self.text
            | self.atc.seen
            | self.sii.seen
            | self.mdcv.seen
            | self.ave.seen
            | self.clli.seen
            | self.packing
            | self.projection.seen
    }

    pub(super) fn end(&mut self, layers: u64) {
        let affected = self.seen() & layers;
        self.text &= !layers;
        self.text_initial_known &= !layers;
        self.packing &= !layers;
        self.projection.blocked &= !layers;
        self.projection.seen &= !layers;
        self.atc.end(layers, &mut self.active);
        self.sii.end(layers, &mut self.shutter);
        self.mdcv.end(layers, &mut self.lighting.mastering);
        self.ave.end(layers, &mut self.lighting.ambient);
        self.clli.end(layers, &mut self.lighting.content);
        if affected == 0 {
            return;
        }
        if self.seen() == 0 {
            self.table = None;
            return;
        }
        let table = Arc::make_mut(self.table.as_mut().expect("active CLVS history"));
        table.scopes.retain(|&(_, layer), scope| {
            if layers & (1 << layer) != 0 {
                table.count -= scope.len();
                false
            } else {
                true
            }
        });
        table.payloads.retain(|raw, (_, mask)| {
            *mask &= !layers;
            if *mask == 0 {
                table.retained -= raw.len();
                false
            } else {
                true
            }
        });
    }

    pub(super) fn observe(
        &mut self,
        mut layers: u64,
        whole: u64,
        ids: &[u16],
        update: Update,
    ) -> VvcCodecResult<()> {
        if layers == 0 {
            return Ok(());
        }
        let (kind, seen_layers, conflict) = match update {
            Update::Text(purpose, id, _) => {
                // §8.35.2 requires the same key on an identified first PU,
                // independently of whether an earlier update was cancelled.
                let kind = Kind::Text(purpose, id);
                let mut check = layers & self.text_initial_known;
                while check != 0 {
                    let layer = check.trailing_zeros() as u8;
                    check &= check - 1;
                    if !self
                        .table
                        .as_ref()
                        .is_some_and(|t| t.scopes.contains_key(&(kind, layer)))
                    {
                        return Err(VvcCodecError::picture(
                            "text description ID missing on initial CLVS picture",
                        ));
                    }
                }
                (
                    kind,
                    &mut self.text,
                    "different text descriptions for the same CLVS identifier",
                )
            }
            Update::Transfer(..) => (
                Kind::Transfer,
                self.atc.check(
                    layers,
                    "alternative transfer characteristics missing on initial IRAP",
                )?,
                "different alternative transfer characteristics for the same CLVS target",
            ),
            Update::Shutter(..) => (
                Kind::Shutter,
                self.sii
                    .check(layers, "shutter interval missing on initial picture")?,
                "different shutter intervals for the same CLVS target",
            ),
            Update::Light(Declaration::Mastering(_), _) => (
                Kind::Mastering,
                self.mdcv
                    .check(layers, "mastering display missing on initial picture")?,
                "different mastering displays for the same CLVS target",
            ),
            Update::Light(Declaration::Content(_), _) => (
                Kind::Content,
                &mut self.clli.seen,
                "different content light levels for the same CLVS target",
            ),
            Update::Light(Declaration::Ambient(_), _) => (
                Kind::Ambient,
                self.ave.check(
                    layers,
                    "ambient viewing environment missing on initial IRAP",
                )?,
                "different ambient viewing environments for the same CLVS target",
            ),
            Update::Projection(_) => (
                Kind::Projection,
                self.projection
                    .check(layers, "projection missing on initial CLVS picture")?,
                "different projection types for the same CLVS target",
            ),
            Update::Packing(_) => (
                Kind::Packing,
                &mut self.packing,
                "different frame packing self-containment flags for the same CLVS target",
            ),
        };
        // An identical repetition cannot change a whole-picture scope.
        // Avoid copying the validation table even for a narrower target.
        if let Some(table) = &self.table
            && layers & *seen_layers != 0
        {
            let identity = match &update {
                Update::Projection(kind) => Some(Identity::Projection(*kind)),
                Update::Packing(flags) => Some(Identity::Packing(*flags)),
                Update::Transfer(info, None) => Some(Identity::Transfer(*info)),
                Update::Text(_, _, raw)
                | Update::Transfer(_, Some(raw))
                | Update::Shutter(_, raw)
                | Update::Light(_, raw) => table
                    .payloads
                    .get(raw)
                    .map(|&(index, _)| Identity::Payload(index)),
            };
            let mut seen = layers & *seen_layers;
            while seen != 0 {
                let layer = seen.trailing_zeros() as u8;
                seen &= seen - 1;
                if let Some(Target::Whole(old)) = table.scopes.get(&(kind, layer)) {
                    if Some(*old) != identity {
                        return Err(VvcCodecError::picture(conflict));
                    }
                    layers &= !(1 << layer);
                }
            }
            if layers == 0 {
                return Ok(());
            }
        }
        let table = Arc::make_mut(self.table.get_or_insert_with(Default::default));
        let identity = match &update {
            Update::Projection(kind) => Identity::Projection(*kind),
            Update::Packing(flags) => Identity::Packing(*flags),
            Update::Transfer(info, None) => Identity::Transfer(*info),
            Update::Text(_, _, raw)
            | Update::Transfer(_, Some(raw))
            | Update::Shutter(_, raw)
            | Update::Light(_, raw) => Identity::Payload(table.intern(raw.clone(), layers)?),
        };
        *seen_layers |= layers;
        while layers != 0 {
            let layer = layers.trailing_zeros() as u8;
            layers &= layers - 1;
            let whole = whole & (1u64 << layer) != 0;
            let scope = table
                .scopes
                .entry((kind, layer))
                .or_insert_with(|| Target::Parts(HashMap::new()));
            table.count -= scope.len();
            if !scope.accepts(if whole { &[] } else { ids }, identity) {
                return Err(VvcCodecError::picture(conflict));
            }
            table.count += scope.len();
            if table.count > MAX_AU_TARGETS {
                return Err(WireCodecError::LengthOverflow {
                    value: table.count,
                    max: MAX_AU_TARGETS,
                }
                .into());
            }
            match update {
                Update::Transfer(value, _) => self.active.set(layer, whole, value),
                Update::Shutter(value, _) => self.shutter.set(layer, whole, value),
                Update::Light(Declaration::Mastering(value), _) => {
                    self.lighting.mastering.set(layer, whole, value)
                }
                Update::Light(Declaration::Content(value), _) => {
                    self.lighting.content.set(layer, whole, value)
                }
                Update::Light(Declaration::Ambient(value), _) => {
                    self.lighting.ambient.set(layer, whole, value)
                }
                Update::Text(..) | Update::Packing(_) | Update::Projection(_) => {} // display persistence follows output order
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
                .observe(layers, layers, &[], Update::Transfer(PQ, Some(raw.clone())))
                .unwrap();
        }
        history.finish(7, 7);
        let first = history.clone();
        assert_eq!(first.table.as_ref().unwrap().retained, raw.len());
        history.end(1);
        assert!(history.active.get(VvcLayerId::BASE).is_none());
        assert_eq!(history.table.as_ref().unwrap().retained, raw.len());
        history
            .observe(1, 1, &[], Update::Transfer(PQ, None))
            .unwrap();
        history.end(2);
        assert_eq!(history.table.as_ref().unwrap().retained, 0);
        assert!(
            history
                .observe(4, 4, &[], Update::Transfer(PQ, None))
                .is_err()
        );
        history.end(4);
        history
            .observe(4, 4, &[], Update::Transfer(PQ, None))
            .unwrap();
        let mut repeat = history.clone();
        repeat
            .observe(5, 0, &[3], Update::Transfer(PQ, None))
            .unwrap();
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
    fn retained_payloads_and_scope_counts_are_shared_across_types() {
        use codec_h26x::VvcShutterDuration;
        let mut history = History::default();
        let bytes = Bytes::from_static(&[0, 0, 3, 0xe8, 0x80, 0, 0, 0x32, 0x40]);
        let shutter = VvcShutterInterval {
            sii_time_scale: 1000,
            duration: VvcShutterDuration::Fixed(100),
        };
        let update = || Update::Shutter(shutter, bytes.clone());
        history.observe(3, 3, &[], update()).unwrap();
        history
            .observe(1, 1, &[], Update::Transfer(PQ, None))
            .unwrap();
        history.finish(3, 3);
        let snapshot = history.clone();
        history.observe(3, 0, &[5], update()).unwrap();
        assert!(Arc::ptr_eq(
            snapshot.table.as_ref().unwrap(),
            history.table.as_ref().unwrap()
        ));
        let table = history.table.as_ref().unwrap();
        assert_eq!((table.retained, table.count), (bytes.len(), 3));
        history.end(1);
        assert_eq!(history.table.as_ref().unwrap().retained, bytes.len());
        assert!(history.shutter.get(VvcLayerId::BASE).is_none());
        assert_eq!(snapshot.shutter.get(VvcLayerId::BASE), Some(shutter));
        history.end(2);
        assert!(history.table.is_none());
    }

    #[test]
    fn subpicture_ids_cannot_grow_across_aus_without_bound() {
        let mut history = History::default();
        // Many small, disjoint updates. Revisiting an existing ID is free.
        for base in (0..=u16::MAX).step_by(256) {
            let ids: Vec<_> = (base..=base + 255).collect();
            history
                .observe(1, 0, &ids, Update::Transfer(PQ, None))
                .unwrap();
        }
        history
            .observe(1, 0, &[0], Update::Transfer(PQ, None))
            .unwrap();
        for update in [
            Update::Transfer(PQ, None),
            Update::Packing([false, true]),
            Update::Light(
                Declaration::Content(codec_h26x::ContentLight {
                    max_content_light_level: 1000,
                    max_pic_average_light_level: 400,
                }),
                Bytes::from_static(&[3, 0xe8, 1, 0x90]),
            ),
        ] {
            assert!(history.clone().observe(2, 2, &[], update).is_err());
        }
        history.end(1);
        history
            .observe(2, 2, &[], Update::Packing([false, true]))
            .unwrap();
        assert_eq!(history.table.as_ref().unwrap().retained, 0);
        history.end(2);
        assert!(history.table.is_none());
    }
}
