//! The decoding-order predictor is the previous base with the same ID
//! in this layer. It is independent of presentation order and NN selection.
use super::{Predictor, Signal, Source};
use crate::{VvcCodecError, VvcCodecResult, access::VvcAccessUnitAssembler};
use codec_h26x::VvcFaceVideoLayout as Layout;
use std::{
    collections::BTreeMap,
    hash::{BuildHasher, RandomState},
    sync::Arc,
};
use wire_codec::WireCodecError;

const MAX_BYTES: usize = VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES;
const MAX_IDS: usize = super::super::MAX_AU_TARGETS;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Family {
    Face,
    Enhancement,
}

#[derive(Clone)]
enum Base {
    Known {
        au: u64,
        source: Source,
        layout: Predictor,
    },
    /// A base was present but its signalling must be ignored. Neither
    /// a usable layout nor evidence that a base never occurred.
    Unavailable,
}

impl Base {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Known { layout, .. } => layout.retained_heap_bytes(),
            Self::Unavailable => 0,
        }
    }
}

type Page = BTreeMap<u32, Base>;
#[derive(Clone, Default)]
struct Layer {
    pages: BTreeMap<u8, Arc<Page>>,
    count: usize,
    bytes: usize,
}

// A transaction does not copy all the layouts on a single sparse update.
// The keyed page selector never substitutes for full ID comparison.
#[derive(Clone, Default)]
struct Table {
    routing: RandomState,
    layers: BTreeMap<(u8, Family), Arc<Layer>>,
    count: usize,
    bytes: usize,
}

impl Table {
    fn get(&self, layer: u8, family: Family, id: u32) -> Option<&Base> {
        self.layers
            .get(&(layer, family))?
            .pages
            .get(&(self.routing.hash_one(id) as u8))?
            .get(&id)
    }
    fn insert(&mut self, layer: u8, family: Family, id: u32, base: Base) -> VvcCodecResult<()> {
        let previous = self.get(layer, family, id);
        let added = usize::from(previous.is_none());
        let old = previous.map_or(0, Base::heap_bytes);
        let size = base.heap_bytes();
        let bytes = (self.bytes - old).saturating_add(size);
        for (value, max) in [(self.count + added, MAX_IDS), (bytes, MAX_BYTES)] {
            if value > max {
                return Err(WireCodecError::LengthOverflow { value, max }.into());
            }
        }
        self.count += added;
        self.bytes = bytes;
        let key = self.routing.hash_one(id) as u8;
        let layer = Arc::make_mut(self.layers.entry((layer, family)).or_default());
        layer.bytes = layer.bytes - old + size;
        layer.count += added;
        Arc::make_mut(layer.pages.entry(key).or_default()).insert(id, base);
        Ok(())
    }
    fn remove(&mut self, layer: u8, family: Family) {
        if let Some(old) = self.layers.remove(&(layer, family)) {
            self.count -= old.count;
            self.bytes -= old.bytes;
        }
    }
}

#[derive(Clone, Default)]
pub(in crate::access::assembler::repetition) struct History {
    complete: u64,
    au: u64,
    table: Option<Arc<Table>>,
}

impl History {
    pub(in crate::access::assembler::repetition) fn end(&mut self, mut layers: u64) {
        self.complete &= !layers;
        if layers == 0 {
            return;
        }
        if let Some(table) = &mut self.table {
            let table = Arc::make_mut(table);
            while layers != 0 {
                let layer = layers.trailing_zeros() as u8;
                layers &= layers - 1;
                table.remove(layer, Family::Face);
                table.remove(layer, Family::Enhancement);
            }
        }
    }
    pub(super) fn forget(&mut self, layer: u8, family: Family) {
        if family == Family::Face {
            self.complete &= !(1u64 << layer);
        }
        if let Some(table) = &mut self.table {
            Arc::make_mut(table).remove(layer, family);
        }
    }
    pub(super) fn begin(&mut self, starts: u64, projected: bool) {
        if projected {
            self.complete = 0;
        } else {
            self.complete |= starts;
        }
        if self.au == u64::MAX {
            // Never invent a wrapped backwards distance.
            *self = Self::default();
        }
        self.au += 1;
    }
    pub(super) fn predictor(&self, layer: u8, signal: Signal) -> Option<&Predictor> {
        let (family, id) = match signal {
            Signal::Face {
                id,
                prediction: Some(_),
                base: false,
                ..
            } => (Family::Face, id),
            Signal::Enhancement {
                id,
                prediction: Some(_),
                base: false,
                ..
            } => (Family::Enhancement, id),
            _ => return None,
        };
        match self.table.as_ref()?.get(layer, family, id)? {
            Base::Known { layout, .. } => Some(layout),
            Base::Unavailable => None,
        }
    }

    pub(super) fn invalidate(&mut self, layer: u8, family: Family, id: u32) -> VvcCodecResult<()> {
        // §8.36.1.2 and §8.36.2.2 inherit from the previous base of
        // this ID, never from a still earlier, readable declaration.
        // A first-GFV check needs to distinguish unknown from absent.
        let checks_first = family == Family::Face && self.complete & (1u64 << layer) != 0;
        if !checks_first
            && self
                .table
                .as_ref()
                .and_then(|t| t.get(layer, family, id))
                .is_none()
        {
            return Ok(());
        }
        Arc::make_mut(self.table.get_or_insert_with(Default::default)).insert(
            layer,
            family,
            id,
            Base::Unavailable,
        )
    }

    pub(super) fn bind(
        &mut self,
        layer: u8,
        family: Family,
        id: u32,
        source: Source,
        layout: Option<Predictor>,
        pupil_max: Option<u64>,
    ) -> VvcCodecResult<Option<(u64, Source)>> {
        if let Some(layout) = layout {
            let entry = Base::Known {
                au: self.au,
                source,
                layout,
            };
            Arc::make_mut(self.table.get_or_insert_with(Default::default))
                .insert(layer, family, id, entry)?;
            return Ok(Some((0, source)));
        }
        let Some(previous) = self
            .table
            .as_ref()
            .and_then(|table| table.get(layer, family, id))
        else {
            if family == Family::Face && self.complete & (1u64 << layer) != 0 {
                return Err(VvcCodecError::picture(
                    "first GFV in CLVS decoding order is not a base",
                ));
            }
            return Ok(None);
        };
        let Base::Known { au, source, layout } = previous else {
            return Ok(None);
        };
        // §8.36.2.2 inherits the precision from the last GEFV base,
        // which can refer to a different GFV ID.
        if let (
            Some(max),
            Layout::Enhancement {
                pupil_precision_minus1: Some(p),
                ..
            },
        ) = (pupil_max, layout.layout())
            && max > 1u64 << (*p + 2)
        {
            return Err(VvcCodecError::picture(
                "GEFV pupil coordinate exceeds inherited precision",
            ));
        }
        Ok(Some((self.au - *au, *source)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcSyntax};

    #[test]
    fn face_video_history_caps_layouts_and_sparse_ids_without_charging_replacements_twice() {
        let base = Base::Known {
            au: 0,
            source: Source {
                raw: 3,
                kept: 2,
                offset: 2,
            },
            // Checked GEFV base with a single 1x1 zero matrix.
            layout: {
                let nal = VvcNalUnit::try_new(
                    VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
                    bytes::Bytes::from_static(&[224, 2, 0xf7, 0xe2, 0x80]),
                )
                .unwrap();
                let VvcSyntax::Sei(m) = nal.syntax() else {
                    panic!()
                };
                m.face_video_payloads().next().unwrap().3.unwrap().clone()
            },
        };
        let bytes = base.heap_bytes();
        let family = Family::Enhancement;
        assert!(bytes > 0);
        let id = (1 << 31) - 1;
        for (count, used) in [(0, MAX_BYTES - bytes), (MAX_IDS - 1, 0)] {
            let mut table = Table {
                count,
                bytes: used,
                ..Table::default()
            };
            table.insert(3, family, id, base.clone()).unwrap();
            table.insert(3, family, id, base.clone()).unwrap();
            assert!(table.insert(0, family, id, base.clone()).is_err());
            assert_eq!((table.count, table.bytes), (count + 1, used + bytes));
            table.insert(3, family, id, Base::Unavailable).unwrap();
            assert_eq!((table.count, table.bytes), (count + 1, used));
            if count == MAX_IDS - 1 {
                assert!(table.insert(3, family, id - 1, Base::Unavailable).is_err());
            }
            table.insert(3, family, id, base.clone()).unwrap();
            assert_eq!((table.count, table.bytes), (count + 1, used + bytes));
            table.remove(3, family);
            assert_eq!((table.count, table.bytes), (count, used));
            table.insert(0, family, id, base.clone()).unwrap();
        }
    }
}
