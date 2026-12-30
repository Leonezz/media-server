//! H.274 §8.22.2. DRI applies in decoding order, independently for
//! each target layer. Keep no reference to the AU that carried it.
use super::Source;
use crate::{VvcLayerId, access::layers::bit};
use codec_h26x::VvcDepthRepresentationInfo;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Binding {
    layers: u64,
    value: Arc<VvcDepthRepresentationInfo>,
    source: Option<Source>,
}

/// At most one value per layer. Multiple targets can share an update.
/// Cloning an AU or a reader normally shares the entire snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::access) struct DepthBindings(Option<Arc<Vec<Binding>>>);

impl DepthBindings {
    pub(in crate::access) fn retained_heap_bytes(&self) -> usize {
        let Some(list) = self.0.as_ref() else {
            return 0;
        };
        let counts = 2 * size_of::<usize>();
        counts
            + size_of::<Vec<Binding>>()
            + list.capacity() * size_of::<Binding>()
            + list
                .iter()
                .map(|b| {
                    counts
                        + size_of_val(&*b.value)
                        + size_of_val(&*b.value.depth_nonlinear_representation_model)
                })
                .sum::<usize>()
    }

    fn get(&self, layer: VvcLayerId) -> Option<&Binding> {
        self.0.as_ref()?.iter().find(|b| b.layers & bit(layer) != 0)
    }

    pub(in crate::access) fn value(
        &self,
        layer: VvcLayerId,
    ) -> Option<&VvcDepthRepresentationInfo> {
        Some(self.get(layer)?.value.as_ref())
    }

    pub(in crate::access) fn update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        let source = self.get(layer)?.source?;
        Some((source.kept, source.offset))
    }

    pub(in crate::access) fn physical_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        let source = self.get(layer)?.source?;
        Some((source.raw, source.offset))
    }

    pub(in crate::access) fn physical_updates(
        &self,
    ) -> impl Iterator<Item = (VvcLayerId, usize, u32)> + '_ {
        self.0
            .iter()
            .flat_map(|list| list.iter())
            .filter_map(|b| Some((b.layers, b.source?)))
            .flat_map(|(mut layers, source)| {
                std::iter::from_fn(move || {
                    if layers == 0 {
                        return None;
                    }
                    let layer = VvcLayerId::try_from(layers.trailing_zeros() as u8)
                        .expect("validated target layer");
                    layers &= layers - 1;
                    Some((layer, source.raw, source.offset))
                })
            })
    }

    pub(super) fn advance(&mut self) {
        if let Some(list) = &mut self.0
            && list.iter().any(|b| b.source.is_some())
        {
            // Never expose an index in the previous AU as a local source.
            for binding in Arc::make_mut(list) {
                binding.source = None;
            }
        }
    }

    pub(in crate::access) fn end(&mut self, layers: u64) {
        if layers != 0
            && let Some(list) = &mut self.0
            && list.iter().any(|b| b.layers & layers != 0)
        {
            Arc::make_mut(list).retain_mut(|b| {
                b.layers &= !layers;
                b.layers != 0
            });
            if list.is_empty() {
                self.0 = None;
            }
        }
    }
}

// Within one AU, intersecting messages must agree under D.2.2. First
// evidence suffices. A subpicture update invalidates an inherited whole
// picture description but cannot itself certify the rest of the picture.
#[derive(Default)]
pub(super) struct Updates {
    bound: u64,
    seen: u64,
}

impl Updates {
    pub(super) fn apply(
        &mut self,
        state: &mut DepthBindings,
        layers: u64,
        whole: u64,
        value: &VvcDepthRepresentationInfo,
        source: (usize, usize, u32),
    ) {
        let fresh = whole & !self.bound;
        let changed = fresh | (layers & !self.seen);
        if changed == 0 {
            return;
        }
        self.seen |= layers;
        state.end(changed);
        if fresh != 0 {
            self.bound |= fresh;
            let (raw, kept, offset) = source;
            Arc::make_mut(state.0.get_or_insert_with(Default::default)).push(Binding {
                layers: fresh,
                value: Arc::new(value.clone()),
                source: Some(Source { raw, kept, offset }),
            });
        }
    }
}
