//! H.274 §§8.28.1.2 and 8.28.2.2. Resolve the selected ID in decoding
//! order; apply the activation and check its coverage only on a DPB bump.
use super::{OutputError, OutputResult, VvcOrderSignal, VvcSeiSource};
use crate::{
    VvcCodecError, VvcCodecResult,
    access::{OutputSignals, VvcNeuralUpdate as Update, VvcNeuralUpdateKind as Kind},
};
use codec_h26x::VvcSeiMessages;
use std::collections::BTreeMap;
use wire_codec::WireCodecError;

mod view;
use view::View;
pub use view::{VvcNeuralFilterEntry, VvcNeuralFilterState, VvcNeuralFiltersOutput};

type Source<T> = VvcSeiSource<T>;
type State<T> = VvcNeuralFilterState<T>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    order: u64,
    poc: i32,
}

#[derive(Clone, Copy, Debug)]
struct Definition<T> {
    source: Source<T>,
    stamp: Stamp,
    shown: bool,
    // A first observation after selection can be a repeat of an earlier
    // base. Its POC cannot then prove where the applicability began.
    first: bool,
}

#[derive(Clone, Debug)]
struct Filter<T> {
    base: Definition<T>,
    update: Option<Definition<T>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Item<T> {
    value: VvcNeuralFilterEntry<T>,
    // Only a target that is itself an update can be superseded by a 210.
    target: Option<Stamp>,
}

#[derive(Clone, Copy, Debug)]
struct Replacement {
    stamp: Stamp,
    whole: bool,
}

impl<T: Copy> Item<T> {
    fn unknown(&mut self) {
        self.value.state = State::Unknown;
        self.target = None;
    }

    fn conflict(&self) -> OutputError<T> {
        let source = self.value.source;
        OutputError::Signal {
            id: source.id,
            signal: VvcOrderSignal::NeuralFilter {
                nal: source.nal,
                rbsp_offset: source.rbsp_offset,
            },
            reason: "NNPFA persists outside its target NNPFC pictures",
        }
    }

    // The end of an update's interval requires BOTH a subsequent
    // declaration in decoding order and a following picture in output order.
    fn superseded(&mut self, next: Replacement) -> bool {
        if let Some(target) = self.target
            && next.stamp.order > target.order
            && next.stamp.poc > target.poc
        {
            if next.whole {
                return true;
            }
            self.unknown();
        }
        false
    }
}

fn source<T>(id: T, u: Update) -> Source<T> {
    Source {
        id,
        nal: u.nal,
        rbsp_offset: u.rbsp_offset,
    }
}

#[derive(Clone, Copy, Debug)]
struct Activation<T> {
    item: Item<T>,
    partial: bool,
    persistent: bool,
    conflict: bool,
}

impl<T: Copy> Activation<T> {
    fn bind(id: T, key: u32, poc: i32, u: Update, filter: Option<&Filter<T>>) -> Self {
        let mut current = Self {
            item: Item {
                value: VvcNeuralFilterEntry {
                    target_id: key,
                    source: source(id, u),
                    state: State::Unknown,
                },
                target: None,
            },
            partial: !u.whole_picture,
            persistent: false,
            conflict: false,
        };
        let Kind::Activation {
            base, persistent, ..
        } = u.kind
        else {
            debug_assert!(matches!(u.kind, Kind::Cancel { .. }));
            if !current.partial {
                current.item.value.state = State::Cancelled;
            }
            return current;
        };
        current.persistent = persistent;
        let Some(filter) = filter.filter(|_| u.target_known) else {
            return current;
        };
        let target = if base {
            filter.base
        } else if let Some(target) = filter.update {
            target
        } else {
            return current;
        };
        if !target.shown {
            return current;
        }
        if target.stamp.poc > poc {
            // Do not fail a picture while it is merely queued. A subsequent
            // CVSS may discard it without an output decision.
            current.conflict = target.first;
            return current;
        }
        current.item.value.state = State::Activated {
            persistent,
            base: filter.base.source,
            update: (!base).then_some(target.source),
        };
        current.item.target = (!base).then_some(target.stamp);
        current
    }
}

#[derive(Default)]
struct Local {
    base: Option<(Update, bool)>,
    early: Option<Update>,
    late: Option<Update>,
    activation: Option<Update>,
}

fn collect(input: OutputSignals<'_>) -> BTreeMap<u32, Local> {
    let mut grouped = BTreeMap::<u32, Local>::new();
    let Some(input) = input.neural else {
        return grouped;
    };
    for (u, first) in input.records(false) {
        match u.kind {
            Kind::Characteristics {
                id,
                base,
                ignored: false,
            } => {
                let updates = grouped.entry(id).or_default();
                if base {
                    if u.whole_picture {
                        updates.base.get_or_insert((u, first));
                    }
                } else if u.before_first_vcl {
                    updates.early = Some(u);
                } else {
                    updates.late = Some(u);
                }
            }
            Kind::Activation { target_id, .. } | Kind::Cancel { target_id } => {
                let entry = &mut grouped.entry(target_id).or_default().activation;
                // D.2.2 already established byte equality for this target.
                // A whole repeat supplies stronger evidence than a partial one.
                if entry.is_none_or(|old| !old.whole_picture && u.whole_picture) {
                    *entry = Some(u);
                }
            }
            _ => (),
        }
    }
    grouped
}

#[derive(Clone, Debug)]
struct Change<T> {
    replacement: Option<Replacement>,
    activation: Option<Activation<T>>,
}

type Changes<T> = BTreeMap<u32, Change<T>>;

#[derive(Clone, Debug)]
pub(super) struct History<T> {
    // At most one base and one current update per ID in this CLVS.
    catalog: BTreeMap<u32, Filter<T>>,
    pending: BTreeMap<u64, Changes<T>>,
    active: View<T>,
}
impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            catalog: BTreeMap::new(),
            pending: BTreeMap::new(),
            active: View::default(),
        }
    }
}

// Independent upper bounds for decoding evidence, still-queued changes
// and the active output view. Released snapshots belong to their caller.
#[derive(Clone, Debug, Default)]
pub(super) struct Budget {
    order: u64,
    keys: usize,
    queued: usize,
    active: usize,
}
fn checked(value: usize) -> VvcCodecResult<usize> {
    const MAX: usize = VvcSeiMessages::MAX_LAYER_TARGETS;
    if value > MAX {
        return Err(WireCodecError::LengthOverflow { value, max: MAX }.into());
    }
    Ok(value)
}

impl Budget {
    pub(super) fn queue<T: Copy>(
        &mut self,
        history: &mut Option<Box<History<T>>>,
        input: OutputSignals<'_>,
        id: T,
        poc: i32,
        shown: bool,
    ) -> VvcCodecResult<Option<u64>> {
        let grouped = collect(input);
        if grouped.is_empty() {
            return Ok(None);
        }
        self.order = self
            .order
            .checked_add(1)
            .ok_or_else(|| VvcCodecError::picture("NNPFC decoding order overflow"))?;
        let order = self.order;
        let stamp = Stamp { order, poc };
        let h = history.get_or_insert_with(Default::default);
        let mut changes = Changes::new();
        for (key, local) in grouped {
            let definition = |u: Update, first| Definition {
                source: source(id, u),
                stamp,
                shown,
                first,
            };
            if let Some((u, first)) = local.base
                && let std::collections::btree_map::Entry::Vacant(e) = h.catalog.entry(key)
            {
                self.keys = checked(self.keys + 1)?;
                e.insert(Filter {
                    base: definition(u, first),
                    update: None,
                });
            }
            let mut filter = h.catalog.get_mut(&key);
            if let Some(u) = local.early
                && let Some(f) = &mut filter
            {
                f.update = u.whole_picture.then(|| definition(u, true));
            }
            let activation = local
                .activation
                .filter(|_| shown)
                .map(|u| Activation::bind(id, key, poc, u, filter.as_deref()));
            // A post-VCL update is relevant to future target selections,
            // but cannot replace this picture's pre-VCL choice.
            if let Some(u) = local.late
                && let Some(f) = filter
            {
                f.update = u.whole_picture.then(|| definition(u, true));
            }
            let replacement = local.late.or(local.early).map(|u| Replacement {
                stamp,
                whole: u.whole_picture,
            });
            if shown && (activation.is_some() || replacement.is_some()) {
                self.queued = checked(self.queued + 1)?;
                changes.insert(
                    key,
                    Change {
                        activation,
                        replacement,
                    },
                );
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        h.pending.insert(order, changes);
        Ok(Some(order))
    }

    pub(super) fn retire<T>(&mut self, history: Option<Box<History<T>>>) {
        if let Some(h) = history {
            debug_assert!(h.pending.is_empty());
            self.keys -= h.catalog.len();
            self.active -= h.active.len;
        }
    }

    pub(super) fn release<T: Copy>(
        &mut self,
        history: &mut Option<Box<History<T>>>,
        id: T,
        order: Option<u64>,
        out: &mut Vec<VvcNeuralFiltersOutput<T>>,
    ) -> OutputResult<T, ()> {
        let Some(h) = history else { return Ok(()) };
        let current = if let Some(order) = order {
            let changes = h.pending.remove(&order).expect("queued NNPF evidence");
            self.queued -= changes.len();
            let other = self.active - h.active.len;
            let current = h.apply(changes)?;
            self.active = checked(other + h.active.len)?;
            current
        } else {
            h.active.clone()
        };
        if current.len != 0 {
            out.push(VvcNeuralFiltersOutput { id, view: current });
        }
        Ok(())
    }
}

impl<T: Copy> History<T> {
    fn apply(&mut self, changes: Changes<T>) -> OutputResult<T, View<T>> {
        let mut edits = BTreeMap::new();
        let mut once = BTreeMap::new();
        for (key, change) in changes {
            let mut old = self.active.get(key);
            let mut current = change.activation;
            if let Some(next) = change.replacement {
                // At most one lookup per picture still in the DPB. A
                // later-decoded update can be released before a pending
                // activation. Record the issue; that activation may yet
                // be discarded. Never retain a log of past replacements.
                for queued in self.pending.values_mut() {
                    if let Some(a) = queued.get_mut(&key).and_then(|v| v.activation.as_mut()) {
                        a.conflict |= a.item.superseded(next);
                    }
                }
                if let Some(a) = &mut current {
                    a.conflict |= a.item.superseded(next);
                } else if let Some(old) = &mut old {
                    let applied = old.target.is_some();
                    if old.superseded(next) {
                        return Err(old.conflict());
                    }
                    if applied && old.target.is_none() {
                        edits.insert(key, Some(*old));
                    }
                }
            }
            let Some(a) = current else { continue };
            if a.conflict {
                return Err(a.item.conflict());
            }
            if a.persistent || (a.partial && old.is_some()) {
                edits.insert(key, Some(a.item));
            } else {
                // An explicit one-picture replacement ends the old
                // activation even when the new one is not persistent.
                edits.insert(key, None);
                once.insert(key, Some(a.item));
            }
        }
        self.active = self.active.edit(edits);
        let current = self.active.edit(once);
        checked(current.len)?;
        Ok(current)
    }
}

#[test]
fn neural_active_limits_are_per_tracker_and_independent_of_retained_views() {
    const MAX: usize = VvcSeiMessages::MAX_LAYER_TARGETS;
    // Simulate other live layers occupying all but one slot in the tracker.
    let mut budget = Budget {
        active: MAX - 1,
        ..Budget::default()
    };
    let prepare = |id: u8| {
        let mut h = History::default();
        let mut changes = Changes::new();
        changes.insert(
            7,
            Change {
                replacement: None,
                activation: Some(Activation {
                    item: Item {
                        value: VvcNeuralFilterEntry {
                            target_id: 7,
                            source: Source {
                                id,
                                nal: 3,
                                rbsp_offset: 2,
                            },
                            state: State::Unknown,
                        },
                        target: None,
                    },
                    partial: true,
                    persistent: true,
                    conflict: false,
                }),
            },
        );
        h.pending.insert(1, changes);
        Some(Box::new(h))
    };
    let mut snapshots = Vec::new();
    let mut slot = prepare(1);
    budget.queued = 1;
    budget
        .release(&mut slot, 1, Some(1), &mut snapshots)
        .unwrap();
    assert_eq!((budget.active, budget.queued), (MAX, 0));
    let mut overflow = budget.clone();
    overflow.queued = 1;
    assert!(
        overflow
            .release(&mut prepare(2), 2, Some(1), &mut snapshots)
            .is_err()
    );
    assert_eq!(snapshots.len(), 1);
    budget.retire(slot);
    assert_eq!(budget.active, MAX - 1);
    budget.queued = 1;
    budget
        .release(&mut prepare(3), 3, Some(1), &mut snapshots)
        .unwrap();
    assert_eq!(snapshots[0].get(7).unwrap().source.id, 1);
    assert_eq!(snapshots[1].get(7).unwrap().source.id, 3);
}
