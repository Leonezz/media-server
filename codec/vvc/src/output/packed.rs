//! H.274 §8.39.2 treats the declaration on a target CLVS separately
//! from the layer-list constraints between AUs in output order.
use super::{
    OutputError, OutputResult, VvcDisplayOutput, VvcDisplayState, VvcOrderSignal,
    fields::Persistent,
};
use crate::{
    VvcLayerId,
    access::{PackedGrid, PackedList, VvcLayeredAccessUnit},
};
use codec_h26x::{VvcDisplayUpdate, VvcPackedRegionsInfo};
use std::sync::Arc;

/// H.274 §8.39.2. A bit at position i represents layer identifier i.
/// The target of the declaration need not be its carrier. This reports
/// the selected AU's evidence, not reconstruction of a target picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcPackedRegionsSummary {
    /// Layer of the physical picture unit containing the declaration.
    pub carrier: VvcLayerId,
    /// ListOfPriAssociatedLayers in the declaration.
    pub associated_layers: u64,
    /// Associated layers actually present in the released picture's AU.
    /// They need not all be output pictures or present in this OLS.
    pub present_layers: u64,
    pub persistent: bool,
    pub region_count: u16,
}

/// A selected multilayer AU has at most one PU per assigned layer. Share
/// the actual sample grids and compact rules across its pending pictures.
/// An earlier-output AU can still supply a declaration after this is queued.
#[derive(Clone, Debug)]
pub(super) struct Member<T> {
    layer: VvcLayerId,
    grid: PackedGrid,
    rule: Option<(T, PackedList)>,
}

pub(super) type Group<T> = Arc<[Member<T>]>;

pub(super) fn group<T: Copy, S>(au: &VvcLayeredAccessUnit<S>, ids: &[T]) -> Option<Group<T>> {
    if ids.len() < 2 {
        return None;
    }
    Some(
        au.pictures()
            .zip(ids)
            .map(|(pu, &id)| {
                let layer = pu.layer_id();
                let rule = au.packed_list(layer).map(|list| (id, list));
                Member {
                    layer,
                    grid: PackedGrid::from(pu.config()),
                    rule,
                }
            })
            .collect(),
    )
}

#[derive(Clone, Debug)]
pub(super) struct Order<T> {
    last: Option<Group<T>>,
    // Distinct persistent lists are disjoint, hence at most 56 records.
    lists: Vec<u64>,
}

impl<T> Default for Order<T> {
    fn default() -> Self {
        Self {
            last: None,
            lists: Vec::new(),
        }
    }
}

impl<T: Copy> Order<T> {
    fn observe(&mut self, group: Option<&Group<T>>, id: T, local: &Queued) -> OutputResult<T, ()> {
        // §8.1: any picture released from this AU establishes the AU's
        // output order. A later bump of the same AU must not replay it.
        if let (Some(last), Some(current)) = (&self.last, group)
            && Arc::ptr_eq(last, current)
        {
            return Ok(());
        }
        let single = local
            .list
            .filter(|_| group.is_none())
            .map(|rule| (id, rule));
        let rules = group
            .into_iter()
            .flat_map(|g| g.iter().filter_map(|m| m.rule))
            .chain(single);
        // All new lists are checked before any cancellation. The required
        // cancellation has to be in a strictly intervening AU, including
        // when a transient declaration reasserted the very same list.
        for (id, rule) in rules.clone() {
            if self
                .lists
                .iter()
                .any(|&old| old != rule.layers && old & rule.layers != 0)
            {
                return Err(OutputError::Signal {
                    id,
                    signal: VvcOrderSignal::PackedRegionsList(rule.location(false).0),
                    reason: "overlapping persistent PRI layer lists without intervening cancellation",
                });
            }
        }
        for (_, rule) in rules {
            if rule.layers == 0 {
                // The lowest associated layer is the declaring PU's layer.
                self.lists
                    .retain(|old| old.trailing_zeros() != u32::from(rule.carrier.get()));
            } else if rule.persistent && !self.lists.contains(&rule.layers) {
                self.lists.push(rule.layers);
            }
        }
        self.last = group.cloned();
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(super) struct Update {
    carrier: VvcLayerId,
    whole: bool,
    info: Option<Arc<VvcPackedRegionsInfo>>,
}

impl Update {
    fn persistent(&self) -> bool {
        self.info.as_ref().is_some_and(|v| v.pri_persistence_flag)
    }

    fn state<T>(
        &self,
        group: Option<&Group<T>>,
        own: Option<(VvcLayerId, PackedGrid)>,
    ) -> Result<VvcDisplayState<VvcPackedRegionsSummary>, &'static str> {
        if !self.whole {
            return Ok(VvcDisplayState::Unknown);
        }
        let Some(info) = &self.info else {
            return Ok(VvcDisplayState::Cancelled);
        };
        let associated_layers = info.associated_layers(self.carrier.get());
        let mut present_layers = 0;
        let mut check = |layer: VvcLayerId, grid: PackedGrid| {
            let bit = 1u64 << layer.get();
            if associated_layers & bit != 0 {
                grid.check(info, self.carrier.get(), layer.get())?;
                present_layers |= bit;
            }
            Ok::<_, &'static str>(())
        };
        if let Some(group) = group {
            for member in group.iter() {
                check(member.layer, member.grid)?;
            }
        } else if let Some((layer, grid)) = own {
            check(layer, grid)?;
        }
        Ok(VvcDisplayState::Signalled(VvcPackedRegionsSummary {
            carrier: self.carrier,
            associated_layers,
            present_layers,
            persistent: info.pri_persistence_flag,
            region_count: info.regions.len() as u16,
        }))
    }
}

#[derive(Clone, Debug)]
pub(super) struct Queued {
    list: Option<PackedList>,
    update: Option<(usize, u32, Update)>,
    grid: Option<(VvcLayerId, PackedGrid)>,
}

impl Queued {
    pub(super) fn capture(layer: VvcLayerId, signals: crate::access::OutputSignals<'_>) -> Self {
        Self {
            list: signals.packed_list,
            grid: signals.packed_grid.map(|grid| (layer, grid)),
            update: signals.packed_regions.map(|input| {
                (
                    input.nal,
                    input.offset,
                    Update {
                        carrier: input.carrier,
                        whole: input.whole,
                        info: match input.update {
                            VvcDisplayUpdate::Signalled(info) => Some(info.clone()),
                            VvcDisplayUpdate::Cancelled => None,
                        },
                    },
                )
            }),
        }
    }

    pub(super) fn release<T: Copy>(
        self,
        id: T,
        group: Option<&Group<T>>,
        order: &mut Order<T>,
        history: &mut Persistent<T, Update>,
        out: &mut Vec<VvcDisplayOutput<T, VvcPackedRegionsSummary>>,
    ) -> OutputResult<T, ()> {
        order.observe(group, id, &self)?;
        let previous = history.0.is_some();
        if let Some((source, update)) = history.release(id, self.update, |v| {
            v.persistent() || (!v.whole && previous)
        }) {
            let state = update
                .state(group, self.grid)
                .map_err(|reason| OutputError::Signal {
                    id: source.id,
                    signal: VvcOrderSignal::PackedRegions(source.nal),
                    reason,
                })?;
            out.push(VvcDisplayOutput { id, source, state });
        }
        Ok(())
    }
}
