//! Exact per-NAL prediction evidence for a later wire read. Only base
//! descriptors are shared. No old payload, matrix values or model bytes.
use super::{Event, Predictor, Signal, Source};
use crate::{VvcLayerId, VvcNaluHeader};
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcFaceVideoContext(Arc<Bindings>);

#[derive(Debug, PartialEq, Eq)]
struct Bindings {
    layer: VvcLayerId,
    tid: u8,
    slots: Vec<(u32, Signal, Predictor)>,
    layouts: usize,
}

impl VvcFaceVideoContext {
    fn own_bytes(&self) -> usize {
        size_of::<Bindings>()
            + 2 * size_of::<usize>()
            + self.0.slots.capacity() * size_of::<(u32, Signal, Predictor)>()
    }
    /// Includes each distinct base layout used by this NAL once.
    pub fn retained_heap_bytes(&self) -> usize {
        self.own_bytes() + self.0.layouts
    }
    pub(in crate::access) fn resolve(
        &self,
        header: VvcNaluHeader,
        offset: u32,
    ) -> Option<(Signal, Predictor)> {
        if self.0.layer != header.nuh_layer_id || self.0.tid != header.temporal_id() {
            return None;
        }
        let index = self.0.slots.binary_search_by_key(&offset, |v| v.0).ok()?;
        let (_, signal, layout) = &self.0.slots[index];
        Some((*signal, layout.clone()))
    }
}

// Bounded by MAX_AU_TARGETS. Count a predictor once across references to
// the same declaring AU, raw NAL and payload offset. Each layout already
// satisfies the aggregate history limit, or came from this bounded AU.
type Key = (u64, usize, u32);
#[derive(Default)]
pub(super) struct Budget {
    au: BTreeSet<Key>,
    nal: BTreeSet<Key>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Index {
    entries: Vec<(Source, VvcFaceVideoContext)>,
    layouts: usize,
}

impl Index {
    pub(super) fn heap_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<(Source, VvcFaceVideoContext)>()
            + self
                .entries
                .iter()
                .map(|(_, ctx)| ctx.own_bytes())
                .sum::<usize>()
            + self.layouts
    }
    pub(super) fn get(&self, nal: usize, physical: bool) -> Option<&VvcFaceVideoContext> {
        let index = self
            .entries
            .binary_search_by_key(&nal, |(s, _)| s.location(physical).0)
            .ok()?;
        Some(&self.entries[index].1)
    }
    pub(super) fn insert(
        &mut self,
        event: &Event,
        tid: u8,
        layout: &Predictor,
        (age, base): (u64, Source),
        charged: &mut Budget,
    ) {
        if self
            .entries
            .last()
            .is_none_or(|(source, _)| source.raw != event.source.raw)
        {
            charged.nal.clear();
            self.entries.push((
                event.source,
                VvcFaceVideoContext(Arc::new(Bindings {
                    layer: event.layer,
                    tid,
                    slots: Vec::new(),
                    layouts: 0,
                })),
            ));
        }
        let (_, context) = self.entries.last_mut().expect("current NAL");
        let bindings =
            Arc::get_mut(&mut context.0).expect("contexts are published only after AU validation");
        let key = (age, base.raw, base.offset);
        if charged.au.insert(key) {
            self.layouts += layout.retained_heap_bytes();
        }
        if charged.nal.insert(key) {
            bindings.layouts += layout.retained_heap_bytes();
        }
        bindings
            .slots
            .push((event.source.offset, event.signal, layout.clone()));
    }
}
