//! H.274 §§8.30.1.2 and 8.30.2.2. Match the current PU's actual filters
//! to candidate chains. This is distinct from checking that a PON and an
//! SPO share at least one stage. No chain is selected or evaluated.
use super::{super::neural::layers as bits, ChainBudget, History, Pending, Source};
use crate::VvcCodecError;
use bytes::Bytes;
use codec_h26x::{
    VvcProcessingEntry as Entry, VvcProcessingNeural as Filter, VvcProcessingSuitability,
    VvcProcessingType as Kind, VvcSeiProcessingOrder as Order,
};
use std::collections::{BTreeMap, BTreeSet};

type Suitability = [VvcProcessingSuitability; 2];
type Result<T> = std::result::Result<T, (usize, VvcCodecError)>;

#[derive(Clone, Copy)]
enum Scope {
    // An ordinary 211 uses its own decoding-order selection. §8.30.2.2
    // forbids a PON from changing an unwrapped message's effect.
    Direct(Option<Suitability>),
    Wrapped { stage: u8, container: usize },
}

pub(super) struct Fact {
    source: Source,
    layers: u64,
    before: u64,
    // A slice of the current AU only; processing prefixes are <= 256 bits.
    prefix: Bytes,
    filter: Filter,
    scope: Scope,
}

impl Fact {
    pub(super) fn wrapped(
        source: Source,
        layers: u64,
        before: u64,
        data: &Bytes,
        filter: Filter,
        stage: u8,
        container: usize,
    ) -> Self {
        Self {
            source,
            layers,
            before,
            prefix: data.slice(..data.len().min(32)),
            filter,
            scope: Scope::Wrapped { stage, container },
        }
    }

    fn stage(&self) -> Option<u8> {
        match self.scope {
            Scope::Direct(_) => None,
            Scope::Wrapped { stage, .. } => Some(stage),
        }
    }
}

impl Pending {
    pub(in crate::access::assembler::repetition) fn has_orders(&self, history: &History) -> bool {
        !self.orders.is_empty() || history.layers.is_some()
    }

    pub(in crate::access::assembler::repetition) fn direct(
        &mut self,
        source: Source,
        layers: u64,
        before: u64,
        data: &Bytes,
        filter: Filter,
        selected: Option<Suitability>,
    ) {
        self.filters.push(Fact {
            source,
            layers,
            before,
            prefix: data.slice(..data.len().min(32)),
            filter,
            scope: Scope::Direct(selected),
        });
    }

    pub(super) fn check_filters(&self, actual: u64, history: &History) -> Result<()> {
        if self.filters.is_empty() {
            return Ok(());
        }
        let Some(layers) = &history.layers else {
            return Ok(());
        };
        // Each source-to-chain edge and each inspected entry are charged
        // before expansion. No per-chain payload copies or retained log.
        let mut work = ChainBudget::default();
        let mut groups = BTreeMap::<(u8, u8), Vec<&Fact>>::new();
        for item in &self.filters {
            let raw = item.source.raw;
            for l in bits(item.layers & actual) {
                let Some(layer) = layers.get(&l) else {
                    continue;
                };
                let mut add = |id: u8| groups.entry((l, id)).or_default().push(item);
                match item.scope {
                    Scope::Direct(_) => {
                        work.charge(layer.direct_filters.len())
                            .map_err(|e| (raw, e))?;
                        for &id in &layer.direct_filters {
                            add(id);
                        }
                    }
                    Scope::Wrapped { container, .. } => {
                        let ids = &self.containers[container].ids;
                        let wrapped = &layer.wrapped_filters;
                        work.charge(ids.len().min(wrapped.len()))
                            .map_err(|e| (raw, e))?;
                        if ids.len() <= wrapped.len() {
                            for &id in ids {
                                if wrapped.contains(&id) {
                                    add(id);
                                }
                            }
                        } else {
                            for &id in wrapped {
                                if ids.binary_search(&id).is_ok() {
                                    add(id);
                                }
                            }
                        }
                    }
                }
            }
        }
        // §8.30.1.2 freezes the shape, not the prefix values. Use explicit
        // current declarations, or an unambiguous earlier declaration.
        for &(raw, mask, ref order) in &self.orders {
            for l in bits(mask & actual) {
                let key = (l, order.po_id);
                if let Some(items) = groups.get(&key)
                    && layers[&l].chains[&order.po_id].orders.len() > 1
                {
                    work.charge(items.len() + order.entries.len())
                        .map_err(|e| (raw, e))?;
                    check(order, items, l)?;
                }
            }
        }
        for ((l, id), items) in groups {
            if let [order] = layers[&l].chains[&id].orders.as_slice() {
                work.charge(order.entries.len())
                    .map_err(|e| (items[0].source.raw, e))?;
                check(order, &items, l)?;
            }
        }
        Ok(())
    }
}

// Match a non-byte-aligned prefix by lower bound exactly as for ordinary
// PON association. An unwrapped message has no imposed order number.
// Removing hits in descending stage order visits each fact at most once:
// the greatest matching 210 stage imposes the strongest 211 requirement.
#[derive(Default)]
struct Pool<'a>(BTreeSet<(Option<u8>, &'a [u8], usize)>);

impl<'a> Pool<'a> {
    fn take(&mut self, entry: &'a Entry) -> Option<usize> {
        let stage = entry
            .po_sei_wrapping_flag
            .then_some(entry.po_sei_processing_order);
        let low = entry
            .prefix
            .as_ref()
            .map_or(&[][..], |p| p.po_sei_prefix_data_bit.as_ref());
        let &key = self.0.range((stage, low, 0)..).next()?;
        if key.0 != stage || entry.prefix.as_ref().is_some_and(|p| !p.matches(key.1)) {
            return None;
        }
        self.0.remove(&key);
        Some(key.2)
    }
}

fn check(order: &Order, items: &[&Fact], layer: u8) -> Result<()> {
    let mut characteristics = Pool::default();
    let mut activations = Pool::default();
    for (i, &item) in items.iter().enumerate() {
        let pool = match item.filter {
            Filter::Characteristics { .. } => &mut characteristics,
            Filter::Activation { .. } => &mut activations,
        };
        pool.0.insert((item.stage(), &item.prefix, i));
    }
    let last = order
        .entries
        .iter()
        .rev()
        .find(|e| e.po_sei_payload_type.is_process())
        .map(|e| e.po_sei_processing_order);
    let mut any = None;
    let mut targets = BTreeMap::new();
    let mut definitions = BTreeMap::<(u32, bool), Option<&Fact>>::new();
    let mut final_activations = Vec::new();
    for e in order.entries.iter().rev() {
        let stage = e.po_sei_processing_order;
        match e.po_sei_payload_type {
            Kind::NeuralFilterActivation => {
                if let Some(id) = e.prefix.as_ref().and_then(|p| p.neural_filter_id()) {
                    targets.entry(id).or_insert(stage);
                } else {
                    any.get_or_insert(stage);
                }
                if last == Some(stage) {
                    while let Some(i) = activations.take(e) {
                        final_activations.push(items[i]);
                    }
                }
            }
            Kind::NeuralFilterCharacteristics => {
                while let Some(i) = characteristics.take(e) {
                    let item = items[i];
                    let Filter::Characteristics { id, base, .. } = item.filter else {
                        unreachable!()
                    };
                    if any.is_none_or(|s| s <= stage)
                        && targets.get(&id).is_none_or(|&s| s <= stage)
                    {
                        return Err((
                            item.source.raw,
                            VvcCodecError::picture("SPO has no later stage for this NNPFC ID"),
                        ));
                    }
                    if base || item.before & (1u64 << layer) != 0 {
                        // No unique local binding if several candidates
                        // could supply the same target in this chain.
                        definitions
                            .entry((id, base))
                            .and_modify(|v| *v = None)
                            .or_insert(Some(item));
                    }
                }
            }
            _ => (),
        }
    }
    let expected = [
        order.po_for_human_viewing_idc,
        order.po_for_machine_analysis_idc,
    ];
    for item in final_activations {
        let Filter::Activation { target_id, base } = item.filter else {
            unreachable!()
        };
        let values = match item.scope {
            Scope::Direct(known) => known,
            Scope::Wrapped { .. } => {
                // Do not invent PON history from an unrelated container or
                // an unassociated declaration. A proven target precedes 211.
                let Some(Some(target)) = definitions.get(&(target_id, base)) else {
                    continue;
                };
                if target.source.location(true) >= item.source.location(true) {
                    continue;
                }
                let Filter::Characteristics { suitability, .. } = target.filter else {
                    unreachable!()
                };
                suitability
            }
        };
        if values.is_some_and(|v| v != expected) {
            return Err((
                item.source.raw,
                VvcCodecError::picture(
                    "SPO suitability differs from final activated neural filter",
                ),
            ));
        }
    }
    Ok(())
}
