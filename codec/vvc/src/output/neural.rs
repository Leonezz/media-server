//! H.274 §§8.28.1.2 and 8.28.2.2. Resolve the selected ID in decoding
//! order; apply the activation and check its coverage only on a DPB bump.
use super::{OutputError, OutputResult, VvcOrderSignal, VvcSeiSource};
use crate::{
    VvcCodecError, VvcCodecResult,
    access::{OutputSignals, VvcNeuralUpdate as Update, VvcNeuralUpdateKind as Kind},
};
use codec_h26x::VvcSeiMessages;
use std::collections::{BTreeMap, BTreeSet};
use wire_codec::WireCodecError;

mod view;
use view::View;
pub use view::{VvcNeuralFilterEntry, VvcNeuralFilterState, VvcNeuralFiltersOutput};

type Source<T> = VvcSeiSource<T>;
type State<T> = VvcNeuralFilterState<T>;

#[derive(Clone, Copy, Debug)]
struct Definition<T> {
    source: Source<T>,
    poc: i32,
    // A first observation after selection can be a repeat of an earlier
    // base. Its POC cannot then prove where the applicability began.
    start_known: bool,
}

#[derive(Clone, Debug)]
struct Filter<T> {
    base: Option<Definition<T>>,
    update: Option<Definition<T>>,
    active_end: End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Item<T> {
    value: VvcNeuralFilterEntry<T>,
    // Only a target that is itself an update can be superseded by a 210.
    target: Option<i32>,
}

// H.274 §8.28.1.2 ends the selected update at a *later decoded*
// update whose POC follows that target. H.266 §3.96 orders even
// non-output pictures by POC. Keep only the earliest bound of each
// kind, never an unbounded log of updates waiting for the next output.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct End {
    partial: Option<i32>,
    whole: Option<i32>,
}

impl End {
    fn observe(&mut self, poc: i32, whole: bool) {
        let first = if whole {
            &mut self.whole
        } else {
            &mut self.partial
        };
        *first = Some(first.map_or(poc, |old| old.min(poc)));
    }

    fn next(self) -> Option<i32> {
        self.partial.into_iter().chain(self.whole).min()
    }

    fn check<T: Copy>(&mut self, poc: i32, item: &mut Item<T>) -> OutputResult<T, ()> {
        if self.whole.is_some_and(|end| end <= poc) {
            return Err(conflict(item.value.source));
        }
        if self.partial.is_some_and(|end| end <= poc) {
            // A local 210 cannot cancel a whole-picture 211. The actual
            // coverage is uncertain but the selected target is still known.
            item.value.state = State::Unknown;
            self.partial = None;
        }
        Ok(())
    }
}

fn conflict<T>(source: Source<T>) -> OutputError<T> {
    OutputError::Signal {
        id: source.id,
        signal: VvcOrderSignal::NeuralFilter {
            nal: source.nal,
            rbsp_offset: source.rbsp_offset,
        },
        reason: "NNPFA persists outside its target NNPFC pictures",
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
    end: End,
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
            end: End::default(),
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
        let Some(filter) = filter else {
            return current;
        };
        let Some(target) = (if base { filter.base } else { filter.update }) else {
            return current;
        };
        if !base && !current.partial {
            // A subpicture-only update cannot identify a whole-picture
            // source. Even then, a valid target must have begun no later
            // than the activation, so a later whole update ends every use.
            current.item.target = Some(if target.start_known { target.poc } else { poc });
        }
        if target.poc > poc {
            // A subsequent CVSS can still discard the queued activation.
            current.conflict = target.start_known && !current.partial;
            return current;
        }
        let Some(anchor) = filter.base.filter(|_| u.target_known) else {
            return current;
        };
        current.item.value.state = State::Activated {
            persistent,
            base: anchor.source,
            update: (!base).then_some(target.source),
        };
        current
    }
}

#[derive(Default)]
struct Local {
    base: Option<(Update, bool)>,
    whole_update: bool,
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
                } else {
                    updates.whole_update |= u.whole_picture;
                    if u.before_first_vcl {
                        updates.early = Some(u);
                    } else {
                        updates.late = Some(u);
                    }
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

type Changes<T> = BTreeMap<u32, Activation<T>>;

#[derive(Clone, Debug)]
pub(super) struct History<T> {
    // At most one base and one current update per ID in this CLVS.
    catalog: BTreeMap<u32, Filter<T>>,
    pending: BTreeMap<i32, Changes<T>>,
    // One next boundary per affected active target in this CLVS.
    due: BTreeSet<(i32, u32)>,
    last_output: Option<i32>,
    used: BTreeMap<(u32, i32), (i32, Source<T>)>,
    active: View<T>,
}
impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            catalog: BTreeMap::new(),
            pending: BTreeMap::new(),
            due: BTreeSet::new(),
            last_output: None,
            used: BTreeMap::new(),
            active: View::default(),
        }
    }
}

// Independent upper bounds for decoding evidence, still-queued changes
// and the active output view. Released snapshots belong to their caller.
#[derive(Clone, Debug, Default)]
pub(super) struct Budget {
    keys: usize,
    queued: usize,
    active: usize,
    archived: usize,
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
    ) -> OutputResult<T, ()> {
        let grouped = collect(input);
        if grouped.is_empty() {
            return Ok(());
        }
        let h = history.get_or_insert_with(Default::default);
        let mut changes = Changes::new();
        for (key, local) in grouped {
            let definition = |u: Update, first| Definition {
                source: source(id, u),
                poc,
                start_known: first,
            };
            if (local.base.is_some() || local.early.is_some() || local.late.is_some())
                && let std::collections::btree_map::Entry::Vacant(e) = h.catalog.entry(key)
            {
                self.keys = checked(self.keys + 1)?;
                e.insert(Filter {
                    base: None,
                    update: None,
                    active_end: End::default(),
                });
            }
            let mut filter = h.catalog.get_mut(&key);
            if let Some(f) = &mut filter {
                if let Some((u, first)) = local.base {
                    f.base.get_or_insert_with(|| definition(u, first));
                }
                if let Some(u) = local.early {
                    f.update = Some(definition(u, u.whole_picture));
                }
            }
            let mut activation = local
                .activation
                .filter(|_| shown)
                .map(|u| Activation::bind(id, key, poc, u, filter.as_deref()));
            // A post-VCL update is relevant to future target selections,
            // but cannot replace this picture's pre-VCL choice.
            if let Some(u) = local.late
                && let Some(f) = filter
            {
                f.update = Some(definition(u, u.whole_picture));
            }
            if local.early.is_some() || local.late.is_some() {
                if local.whole_update {
                    h.check_released(key, poc)?;
                }
                h.update(key, poc, local.whole_update, activation.as_mut());
            }
            if let Some(a) = activation {
                self.queued = checked(self.queued + 1)?;
                changes.insert(key, a);
            }
        }
        if !changes.is_empty() && h.pending.insert(poc, changes).is_some() {
            return Err(VvcCodecError::picture("duplicate pending NNPFA picture").into());
        }
        Ok(())
    }

    pub(super) fn retire<T>(&mut self, history: Option<Box<History<T>>>) {
        if let Some(h) = history {
            debug_assert!(h.pending.is_empty());
            self.keys -= h.catalog.len();
            self.archived -= h.used.len();
            self.active -= h.active.len;
        }
    }

    pub(super) fn release<T: Copy>(
        &mut self,
        history: &mut Option<Box<History<T>>>,
        id: T,
        poc: i32,
        out: &mut Vec<VvcNeuralFiltersOutput<T>>,
    ) -> OutputResult<T, ()> {
        let Some(h) = history else { return Ok(()) };
        let changes = h.pending.remove(&poc).unwrap_or_default();
        self.queued -= changes.len();
        let other = self.active - h.active.len;
        let other_uses = self.archived - h.used.len();
        let current = h.apply(poc, changes)?;
        self.archived = checked(other_uses + h.used.len())?;
        self.active = checked(other + h.active.len)?;
        if current.len != 0 {
            out.push(VvcNeuralFiltersOutput { id, view: current });
        }
        Ok(())
    }
}

impl<T: Copy> History<T> {
    // A non-output picture can arrive after a higher POC has already
    // been bumped. A later whole-picture update at x invalidates a
    // released use exactly when target_poc < x <= output_poc. Store
    // only non-dominated ranges when an activation leaves the view,
    // so the query needs one predecessor lookup, not a scan per frame.
    fn remember(&mut self, key: u32, item: &Item<T>, through: i32) -> VvcCodecResult<()> {
        let Some(start) = item.target.filter(|&start| start < through) else {
            return Ok(());
        };
        while let Some((&older, _)) = self.used.range((key, start)..=(key, i32::MAX)).next_back() {
            self.used.remove(&older);
        }
        checked(self.used.len() + 1)?;
        self.used.insert((key, start), (through, item.value.source));
        Ok(())
    }

    fn check_released(&self, key: u32, poc: i32) -> OutputResult<T, ()> {
        if let Some(item) = self.active.get(key)
            && item.target.is_some_and(|start| start < poc)
            && self.last_output.is_some_and(|through| poc <= through)
        {
            return Err(conflict(item.value.source));
        }
        if let Some((_, &(through, source))) =
            self.used.range((key, i32::MIN)..(key, poc)).next_back()
            && poc <= through
        {
            return Err(conflict(source));
        }
        Ok(())
    }

    fn schedule(&mut self, key: u32, end: End) {
        let Some(f) = self.catalog.get_mut(&key) else {
            debug_assert_eq!(end, End::default());
            return;
        };
        if let Some(old) = f.active_end.next() {
            self.due.remove(&(old, key));
        }
        f.active_end = end;
        if let Some(next) = end.next() {
            self.due.insert((next, key));
        }
    }

    fn update(&mut self, key: u32, poc: i32, whole: bool, current: Option<&mut Activation<T>>) {
        // Visit only previously bound targets, so the decoding-order
        // condition is implicit. A suffix can also end a pre-VCL choice.
        for a in self
            .pending
            .values_mut()
            .filter_map(|m| m.get_mut(&key))
            .chain(current)
        {
            if a.item.target.is_some_and(|start| start < poc) {
                a.end.observe(poc, whole);
            }
        }
        if let Some(start) = self.active.get(key).and_then(|item| item.target)
            && start < poc
        {
            let mut end = self.catalog[&key].active_end;
            end.observe(poc, whole);
            self.schedule(key, end);
        }
    }

    fn apply(&mut self, poc: i32, changes: Changes<T>) -> OutputResult<T, View<T>> {
        let previous = self.last_output.replace(poc);
        if changes.is_empty() && self.due.first().is_none_or(|&(at, _)| at > poc) {
            return Ok(self.active.clone());
        }
        let mut edits = BTreeMap::new();
        let mut once = BTreeMap::new();
        // A new activation or cancellation ends the previous one before
        // checking coverage of this output. Never diagnose a discarded PU.
        for (key, mut a) in changes {
            if a.conflict {
                return Err(conflict(a.item.value.source));
            }
            a.end.check(poc, &mut a.item)?;
            if let Some(through) = previous
                && let Some(old) = self.active.get(key).copied()
            {
                self.remember(key, &old, through)?;
            }
            self.schedule(key, if a.persistent { a.end } else { End::default() });
            if a.persistent || (a.partial && self.active.get(key).is_some()) {
                edits.insert(key, Some(a.item));
            } else {
                // An explicit one-picture replacement ends the old
                // activation even when the new one is not persistent.
                edits.insert(key, None);
                self.remember(key, &a.item, poc)?;
                once.insert(key, Some(a.item));
            }
        }
        while let Some(&(at, key)) = self.due.first()
            && at <= poc
        {
            let mut end = self.catalog[&key].active_end;
            let mut old = *self.active.get(key).expect("scheduled NNPFA");
            end.check(poc, &mut old)?;
            self.schedule(key, end);
            edits.insert(key, Some(old));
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
            Activation {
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
                end: End::default(),
            },
        );
        h.pending.insert(1, changes);
        Some(Box::new(h))
    };
    let mut snapshots = Vec::new();
    let mut slot = prepare(1);
    budget.queued = 1;
    budget.release(&mut slot, 1, 1, &mut snapshots).unwrap();
    assert_eq!((budget.active, budget.queued), (MAX, 0));
    let mut overflow = budget.clone();
    overflow.queued = 1;
    assert!(
        overflow
            .release(&mut prepare(2), 2, 1, &mut snapshots)
            .is_err()
    );
    assert_eq!(snapshots.len(), 1);
    budget.retire(slot);
    assert_eq!(budget.active, MAX - 1);
    budget.queued = 1;
    budget
        .release(&mut prepare(3), 3, 1, &mut snapshots)
        .unwrap();
    assert_eq!(snapshots[0].get(7).unwrap().source.id, 1);
    assert_eq!(snapshots[1].get(7).unwrap().source.id, 3);
}

#[test]
fn neural_released_ranges_are_bounded_per_tracker_and_retired_with_the_layer() {
    const MAX: usize = VvcSeiMessages::MAX_LAYER_TARGETS;
    let mut budget = Budget {
        archived: MAX - 2,
        ..Budget::default()
    };
    let mut history = Some(Box::new(History::default()));
    let mut snapshots = Vec::new();
    for (start, through, retained) in [(1, 3, 1), (4, 6, 2), (2, 9, 2), (0, 10, 1)] {
        let mut changes = Changes::new();
        changes.insert(
            7,
            Activation {
                item: Item {
                    value: VvcNeuralFilterEntry {
                        target_id: 7,
                        source: Source {
                            id: through,
                            nal: 1,
                            rbsp_offset: 2,
                        },
                        state: State::Unknown,
                    },
                    target: Some(start),
                },
                partial: false,
                persistent: false,
                conflict: false,
                end: End::default(),
            },
        );
        budget.queued = 1;
        history.as_mut().unwrap().pending.insert(through, changes);
        if through == 6 {
            let mut full = budget.clone();
            full.archived = MAX;
            assert!(
                full.release(&mut history.clone(), through, through, &mut snapshots)
                    .is_err()
            );
        }
        budget
            .release(&mut history, through, through, &mut snapshots)
            .unwrap();
        let h = history.as_ref().unwrap();
        assert_eq!(h.used.len(), retained);
        assert_eq!(budget.archived, MAX - 2 + retained);
        assert_eq!(budget.active, 0);
        h.check_released(8, through).unwrap();
        h.check_released(7, through + 1).unwrap();
        h.check_released(7, 0).unwrap();
        assert!(
            matches!(h.check_released(7, through), Err(OutputError::Signal { id, .. }) if id == through)
        );
        if through == 6 {
            h.check_released(7, 4).unwrap();
            assert!(matches!(
                h.check_released(7, 3),
                Err(OutputError::Signal { id: 3, .. })
            ));
        }
    }
    budget.retire(history);
    assert_eq!(budget.archived, MAX - 2);
    assert_eq!(snapshots.len(), 4);
    assert_eq!(snapshots[0].get(7).unwrap().source.id, 3);
}
