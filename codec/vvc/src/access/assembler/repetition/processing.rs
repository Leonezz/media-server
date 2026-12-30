//! H.274 §§8.30.1.2 and 8.30.2.2. These declarations describe alternatives.
//! This module checks their associations and does not execute a chain.
use super::{AuSei, PictureTargets, Source, bit, rbsp};
use crate::{VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit};
use bytes::Bytes;
use codec_h26x::{VvcProcessingSignal, VvcProcessingType, VvcSeiMessages, VvcSeiProcessingOrder};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{BuildHasher, RandomState},
    sync::Arc,
};
use wire_codec::WireCodecError;

mod filters;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcProcessingUpdateKind {
    Order {
        po_id: u8,
        ignored: bool,
    },
    /// A container is not evidence that all (or any) of its chains exist.
    Nesting,
    /// Original declaration unreadable. No ID has been inferred.
    InvalidOrder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcProcessingUpdate {
    /// Index in the caller's complete AU, including other carrier layers.
    pub nal: usize,
    /// First byte of the logical payload in that NAL's RBSP.
    pub rbsp_offset: u32,
    pub kind: VvcProcessingUpdateKind,
    /// False for a subpicture selection without proof of entire coverage.
    pub whole_picture: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Update {
    source: Source,
    kind: VvcProcessingUpdateKind,
    layers: u64,
    whole: u64,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(super) struct Updates(Vec<Update>);

impl Updates {
    pub(super) fn heap_bytes(&self) -> usize {
        self.0.capacity() * size_of::<Update>()
    }
}

impl PictureTargets {
    pub(in crate::access) fn processing_updates(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> impl Iterator<Item = VvcProcessingUpdate> + '_ {
        let mask = bit(layer);
        self.processing
            .0
            .iter()
            .filter(move |u| u.layers & mask != 0)
            .map(move |u| VvcProcessingUpdate {
                nal: if physical {
                    u.source.raw
                } else {
                    u.source.kept
                },
                rbsp_offset: u.source.offset,
                kind: u.kind,
                whole_picture: u.whole & mask != 0,
            })
    }
}

// The largest prefix is 256 bits. No complete old NAL, user data,
// interpreting context or output picture needs to survive the AU.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Child {
    kind: u16,
    stage: u8,
    bytes: Box<[u8]>,
}
type Children = Arc<[Child]>;

// H.274 §§8.30.1–2. One PON can address 256 orders of 128 entries
// and contain 256 children. Bound expanded comparisons separately
// from physical AU targets so even the full product fits. Retained
// history uses the same limit, including one slot for each record.
#[derive(Clone, Default)]
struct ChainBudget(usize);

impl ChainBudget {
    const LIMIT: usize = 256 * ((128 + 1) + (256 + 1));

    fn charge(&mut self, n: usize) -> VvcCodecResult<()> {
        self.0 = self.0.saturating_add(n);
        if self.0 > Self::LIMIT {
            return Err(WireCodecError::LengthOverflow {
                value: self.0,
                max: Self::LIMIT,
            }
            .into());
        }
        Ok(())
    }
}

fn same_shape(a: &VvcSeiProcessingOrder, b: &VvcSeiProcessingOrder) -> bool {
    // §8.30.1.2 compares presence, *not* prefix length or content.
    a.po_for_human_viewing_idc == b.po_for_human_viewing_idc
        && a.po_for_machine_analysis_idc == b.po_for_machine_analysis_idc
        && a.po_breadth_first_flag == b.po_breadth_first_flag
        && a.entries.len() == b.entries.len()
        && a.entries.iter().zip(&b.entries).all(|(x, y)| {
            x.po_sei_wrapping_flag == y.po_sei_wrapping_flag
                && x.po_sei_importance_flag == y.po_sei_importance_flag
                && x.po_sei_processing_degree_flag == y.po_sei_processing_degree_flag
                && x.po_sei_payload_type == y.po_sei_payload_type
                && x.po_sei_processing_order == y.po_sei_processing_order
                && x.prefix.is_some() == y.prefix.is_some()
        })
}

#[derive(PartialEq, Eq)]
enum Association {
    Fixed,
    Prefix,
}

fn associate(order: &VvcSeiProcessingOrder, children: &[Child]) -> VvcCodecResult<Association> {
    let mut matched = false;
    // §8.30.2.2 associates a PON child with an SPO by order, type and
    // prefix. The reverse rule in §8.30.1.2 also uses wrapping_flag
    // to choose what a chain would process. We do not select a chain.
    for e in &order.entries {
        let kind = e.po_sei_payload_type as u16;
        let stage = e.po_sei_processing_order;
        let bytes = e
            .prefix
            .as_ref()
            .map_or(&[][..], |p| p.po_sei_prefix_data_bit.as_ref());
        // Unused low bits in a partial prefix octet are zero. Thus this
        // lower bound finds the first possible match, even at 1 or 255 bits.
        let i = children
            .partition_point(|c| (c.kind, c.stage, c.bytes.as_ref()) < (kind, stage, bytes));
        if let Some(c) = children
            .get(i)
            .filter(|c| c.kind == kind && c.stage == stage)
        {
            let Some(prefix) = &e.prefix else {
                return Ok(Association::Fixed);
            };
            matched |= prefix.matches(&c.bytes);
        }
    }
    matched.then_some(Association::Prefix).ok_or_else(|| {
        VvcCodecError::picture("PON has no matching stage in the indicated processing order")
    })
}

#[derive(Clone, Default)]
struct Chain {
    // Keep only distinct prefix variants. Future declarations with
    // the same po_id must also match every earlier container in this CLVS.
    orders: Vec<Arc<VvcSeiProcessingOrder>>,
    // CvsNesting forks at each AU. Page the history so inserting a new
    // signature does not copy the entire CLVS. Hashing only selects a page.
    routing: RandomState,
    containers: BTreeMap<u8, Arc<BTreeSet<Children>>>,
    // Chain-local 210 evidence, independent of ordinary NNPF activations.
    filters: filters::Catalogue,
}

impl Chain {
    fn order(
        &mut self,
        order: &Arc<VvcSeiProcessingOrder>,
        work: &mut ChainBudget,
    ) -> VvcCodecResult<usize> {
        let n = order.entries.len();
        if let Some(first) = self.orders.first() {
            if !same_shape(first, order) {
                return Err(VvcCodecError::picture(
                    "conflicting processing orders for the same po_id",
                ));
            }
            for prior in &self.orders {
                work.charge(n)?;
                if order
                    .entries
                    .iter()
                    .zip(&prior.entries)
                    .all(|(a, b)| a.prefix == b.prefix)
                {
                    return Ok(0);
                }
            }
        }
        for earlier in self.containers.values().flat_map(|page| page.iter()) {
            work.charge(n)?;
            associate(order, earlier)?;
        }
        self.orders.push(order.clone());
        Ok(n + 1)
    }

    fn container(&mut self, children: &Children, work: &mut ChainBudget) -> VvcCodecResult<usize> {
        for order in &self.orders {
            work.charge(order.entries.len())?;
            if associate(order, children)? == Association::Fixed {
                // Every declaration of this ID must retain this unprefixed
                // stage. No future prefix change can invalidate it.
                return Ok(0);
            }
        }
        // A left-truncated CLVS can supply a later SPO. This does not
        // imply an association until that declaration has been checked.
        let page = self
            .containers
            .entry(self.routing.hash_one(children) as u8)
            .or_default();
        if page.contains(children) {
            return Ok(0);
        }
        Arc::make_mut(page).insert(children.clone());
        Ok(children.len() + 1)
    }
}

#[derive(Clone, Default)]
struct Layer {
    // Payload type is at most 226 in H.266 D.12.13.
    direct: [u64; 4],
    prefixed: [u64; 4],
    partial: [u64; 4],
    // A subpicture may redeclare the prefix value without changing the
    // chain's shape. This uncertainty lasts for the rest of this CLVS.
    partial_prefixes: BTreeSet<u8>,
    chains: BTreeMap<u8, Arc<Chain>>,
    // A fixed 8-bit ID space, pruned separately for the two selectors.
    direct_filters: BTreeSet<u8>,
    wrapped_filters: BTreeSet<u8>,
    retained: usize,
}

impl Layer {
    fn order(
        &mut self,
        order: &Arc<VvcSeiProcessingOrder>,
        known: bool,
        work: &mut ChainBudget,
    ) -> VvcCodecResult<usize> {
        let id = order.po_id;
        let previous = self.chains.get(&id).and_then(|c| c.orders.first());
        if known && previous.is_none() && self.partial[usize::from(id / 64)] & (1 << (id % 64)) == 0
        {
            return Err(VvcCodecError::picture(
                "processing order ID absent from first PU of CLVS",
            ));
        }
        for entry in &order.entries {
            if matches!(
                entry.po_sei_payload_type,
                VvcProcessingType::NeuralFilterCharacteristics
                    | VvcProcessingType::NeuralFilterActivation
            ) {
                if entry.po_sei_wrapping_flag {
                    self.wrapped_filters.insert(id);
                } else {
                    self.direct_filters.insert(id);
                }
            }
            if entry.po_sei_wrapping_flag {
                continue;
            }
            let kind = entry.po_sei_payload_type as usize;
            let (current, other) = if entry.prefix.is_some() {
                (&mut self.prefixed, &self.direct)
            } else {
                (&mut self.direct, &self.prefixed)
            };
            let mask = 1 << (kind % 64);
            if other[kind / 64] & mask != 0 {
                return Err(VvcCodecError::picture(
                    "inconsistent direct processing prefix mode across CLVS",
                ));
            }
            current[kind / 64] |= mask;
        }
        Arc::make_mut(self.chains.entry(id).or_default()).order(order, work)
    }
}

#[derive(Clone, Default)]
pub(super) struct History {
    complete: u64,
    // Leave the ordinary SEI path allocation-free. Each AU can amend
    // its own copy and publish only after all target checks succeeded.
    layers: Option<Arc<BTreeMap<u8, Arc<Layer>>>>,
    retained: ChainBudget,
}

impl History {
    pub(super) fn end(&mut self, mask: u64) {
        self.complete &= !mask;
        if mask != 0
            && let Some(layers) = self.layers.as_mut()
        {
            Arc::make_mut(layers).retain(|&id, layer| {
                if mask & (1 << id) == 0 {
                    return true;
                }
                self.retained.0 -= layer.retained;
                false
            });
        }
    }

    fn change(
        &mut self,
        mut mask: u64,
        mut apply: impl FnMut(&mut Layer, bool) -> VvcCodecResult<usize>,
    ) -> VvcCodecResult<()> {
        if mask == 0 {
            return Ok(());
        }
        let layers = Arc::make_mut(self.layers.get_or_insert_with(Default::default));
        while mask != 0 {
            let i = mask.trailing_zeros() as u8;
            mask &= mask - 1;
            let layer = Arc::make_mut(layers.entry(i).or_default());
            let extra = apply(layer, self.complete & (1 << i) != 0)?;
            layer.retained += extra;
            self.retained.charge(extra)?;
        }
        Ok(())
    }
}

struct Container {
    raw: usize,
    layers: u64,
    ids: Vec<u8>,
    children: Children,
}

#[derive(Default)]
pub(super) struct Pending {
    pub(super) projected: bool,
    incomplete: u64,
    orders: Vec<(usize, u64, Arc<VvcSeiProcessingOrder>)>,
    containers: Vec<Container>,
    filters: Vec<filters::Fact>,
    // Chains for which a subpicture-only change prevents a whole-picture
    // conclusion. One layer mask per possible po_id, never one per payload.
    partial_filters: BTreeMap<u8, u64>,
    partial_orders: BTreeMap<u8, u64>,
}

impl Pending {
    fn finish(
        self,
        actual: u64,
        history: &mut History,
        starts: u64,
    ) -> Result<(), (usize, VvcCodecError)> {
        if !self.partial_orders.is_empty() {
            let layers = Arc::make_mut(history.layers.get_or_insert_with(Default::default));
            for (&id, &mask) in &self.partial_orders {
                for l in super::neural::layers(mask & actual) {
                    let layer = Arc::make_mut(layers.entry(l).or_default());
                    if starts & (1u64 << l) != 0 {
                        layer.partial[usize::from(id / 64)] |= 1 << (id % 64);
                    }
                    layer.partial_prefixes.insert(id);
                }
            }
        }
        let mut work = ChainBudget::default();
        for &(raw, layers, ref order) in &self.orders {
            history
                .change(layers & actual, |layer, known| {
                    layer.order(order, known, &mut work)
                })
                .map_err(|e| (raw, e))?;
        }
        // C.6 can have removed the original declaration carrier. Only
        // complete CLVSS observations can establish absence from the first PU.
        if !self.projected {
            history.complete |= starts & !self.incomplete;
        }
        // PON may precede its SPO in the same PU. All order declarations
        // have been seen before any association is tested here.
        for item in &self.containers {
            history
                .change(item.layers & actual, |layer, known| {
                    let mut used = 0;
                    for &id in &item.ids {
                        if known
                            && !layer.chains.contains_key(&id)
                            && layer.partial[usize::from(id / 64)] & (1 << (id % 64)) == 0
                        {
                            // No such chain in the complete first PU. §8.30.2.2
                            // only requires matches for orders actually present.
                            continue;
                        }
                        let chain = Arc::make_mut(layer.chains.entry(id).or_default());
                        work.charge(item.children.len())?;
                        used += chain.container(&item.children, &mut work)?;
                    }
                    Ok(used)
                })
                .map_err(|e| (item.raw, e))?;
        }
        self.check_filters(actual, history)
    }
}

impl AuSei<'_> {
    // The external-AU entry only learns actual VCL membership after
    // consuming the complete unit. It has no inter-picture history.
    pub(in crate::access) fn check_processing(
        &mut self,
        actual: u64,
    ) -> Result<(), (usize, VvcCodecError)> {
        std::mem::take(&mut self.processing).finish(
            actual,
            &mut self.nesting.processing,
            self.targets.lighting.starts,
        )
    }

    pub(super) fn observe_processing(
        &mut self,
        nal: &VvcNalUnit,
        messages: &VvcSeiMessages,
        raw: usize,
        kept: usize,
        bytes: &mut Option<Bytes>,
    ) -> VvcCodecResult<()> {
        use VvcProcessingUpdateKind as Kind;
        for (_, offset, mask, ids, signal) in
            messages.processing_payloads(nal.header().nuh_layer_id.get())
        {
            let layers = mask
                & if self.timing.pictures.is_some() {
                    self.targets.packing.layers
                } else {
                    self.layers
                };
            if layers == 0 {
                continue;
            }
            self.content.charge_layers(layers, self.single, ids)?;
            let whole = if ids.is_empty() {
                layers
            } else {
                layers & self.single
            };
            let starts = self.targets.lighting.starts;
            let kind = match signal {
                VvcProcessingSignal::InvalidOrder => {
                    self.processing.incomplete |= layers & starts;
                    Kind::InvalidOrder
                }
                VvcProcessingSignal::Order(order) => {
                    let po_id = order.po_id;
                    let ignored = order.ignored();
                    // Even ignored or subpicture-only declarations occupy
                    // the physical index, though they create no whole-picture chain.
                    self.content
                        .charge(order.entries.len() * (whole.count_ones() as usize).max(1))?;
                    if !ignored {
                        if whole != layers {
                            *self.processing.partial_orders.entry(po_id).or_default() |=
                                layers & !whole;
                        }
                        if whole != 0 {
                            self.processing.orders.push((raw, whole, order));
                        }
                    }
                    Kind::Order { po_id, ignored }
                }
                VvcProcessingSignal::Nesting(pon) => {
                    self.content.charge(
                        pon.entries.len()
                            + pon.pon_target_po_id.len() * (whole.count_ones() as usize).max(1),
                    )?;
                    if whole != layers
                        && pon.entries.iter().any(|entry| {
                            matches!(
                                entry.message.neural(),
                                Some(codec_h26x::VvcProcessingNeural::Characteristics { .. })
                            )
                        })
                    {
                        for &id in &pon.pon_target_po_id {
                            *self.processing.partial_filters.entry(id).or_default() |=
                                layers & !whole;
                        }
                    }
                    if whole != 0 {
                        let mut ids = pon.pon_target_po_id.to_vec();
                        ids.sort_unstable();
                        ids.dedup();
                        let mut children = Vec::with_capacity(pon.entries.len());
                        for entry in &pon.entries {
                            let m = &entry.message;
                            let Some(kind) = VvcProcessingType::from_code(m.header.kind) else {
                                continue;
                            };
                            let data = super::payload(
                                bytes.get_or_insert_with(|| rbsp(nal)),
                                m.header,
                                m.rbsp_offset,
                            )?;
                            if let Some(signal) = m.neural() {
                                self.processing.filters.push(filters::Fact::wrapped(
                                    Source {
                                        raw,
                                        kept,
                                        offset: m.rbsp_offset,
                                    },
                                    whole,
                                    !self.neural.vcl,
                                    &data,
                                    signal,
                                    entry.pon_processing_order,
                                    self.processing.containers.len(),
                                ));
                            }
                            children.push(Child {
                                kind: kind as u16,
                                stage: entry.pon_processing_order,
                                bytes: data[..data.len().min(32)].into(),
                            });
                        }
                        children.sort_unstable();
                        children.dedup();
                        self.processing.containers.push(Container {
                            raw,
                            layers: whole,
                            ids,
                            children: children.into(),
                        });
                    }
                    Kind::Nesting
                }
            };
            self.targets.processing.0.push(Update {
                source: Source { raw, kept, offset },
                kind,
                layers,
                whole,
            });
        }
        Ok(())
    }
}
