//! Bounded slice evidence. A complete chain is interned once, independently
//! of the number, order or density of the physical slice IDs that select it.

use std::{num::NonZeroU16, sync::Arc};

use imbl::HashMap;
use serde::Serialize;

use super::{
    FrameId, ParameterActivation, ParameterDeclaration, ParameterSnapshot, SnapshotVec, SubUnitId,
};

/// Snapshot-wide AVC/HEVC evidence gaps, independent of query pagination.
/// Counts describe different stages and may overlap. In particular, a failed
/// picture may contain both locally selected slices and unreadable slices.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ParameterCoverage {
    /// The track has no built-in parameter evidence provider.
    pub unavailable: bool,
    /// The collector rejected input or reported an abnormal end.
    pub capture_incomplete: bool,
    /// MP4 samples whose AVC or HEVC descriptions could not be interpreted,
    /// including a blocked track when all its descriptions are AVC or HEVC.
    /// A rejected transaction on a usable description is separate.
    pub uninterpreted_samples: u64,
    /// Records that exposed a gap or are awaiting their wire sources.
    /// A recorded rejection is a known decision and does not count as a gap.
    pub unobserved_parameter_records: usize,
    /// Smallest assigned affected ID. Pending deliveries may not have one yet.
    pub first_unobserved_record: Option<FrameId>,
    /// Parameter observations not retained by the change history budget.
    pub omitted_changes: usize,
    /// Smallest affected record ID. Later records may still be retained.
    pub first_omitted_change: Option<FrameId>,
    /// Successful selection observations dropped by a slice, page or chain limit.
    pub omitted_selections: usize,
    /// Smallest affected unit ID. Later units may still be retained.
    pub first_omitted_selection: Option<SubUnitId>,
    /// Retained selections missing at least one required declaration owner.
    pub unresolved_selections: usize,
    /// Projected samples without a complete set of physical unit IDs.
    pub unindexed_records: usize,
    /// Failed reads, parses, or picture assembly, including rejected records.
    pub failed_pictures: usize,
    /// Retained successful selections that have no complete picture yet.
    pub local_selections: usize,
}

impl ParameterCoverage {
    /// Whether the parameter history was available and retained in full.
    pub fn changes_complete(&self) -> bool {
        !self.unavailable
            && !self.capture_incomplete
            && self.uninterpreted_samples == 0
            && self.unobserved_parameter_records == 0
            && self.omitted_changes == 0
    }

    /// For an existing record, can a gap explain an empty declaration lookup?
    /// Only the earliest affected record is retained for each kind of loss.
    pub fn may_have_missing_declaration(&self, record: FrameId) -> bool {
        self.unavailable
            || self
                .first_unobserved_record
                .into_iter()
                .chain(self.first_omitted_change)
                .any(|first| record >= first)
    }

    /// Whether a negative or exact consumer count is supported by this index.
    /// The capture boundary separately describes which inputs were admitted.
    pub fn is_complete(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn include(&mut self, other: Self) {
        self.unavailable |= other.unavailable;
        self.capture_incomplete |= other.capture_incomplete;
        self.uninterpreted_samples = self
            .uninterpreted_samples
            .saturating_add(other.uninterpreted_samples);
        self.unobserved_parameter_records = self
            .unobserved_parameter_records
            .saturating_add(other.unobserved_parameter_records);
        self.first_unobserved_record = self
            .first_unobserved_record
            .into_iter()
            .chain(other.first_unobserved_record)
            .min();
        self.omitted_changes = self.omitted_changes.saturating_add(other.omitted_changes);
        self.first_omitted_change = self
            .first_omitted_change
            .into_iter()
            .chain(other.first_omitted_change)
            .min();
        self.omitted_selections = self
            .omitted_selections
            .saturating_add(other.omitted_selections);
        self.first_omitted_selection = self
            .first_omitted_selection
            .into_iter()
            .chain(other.first_omitted_selection)
            .min();
        self.unresolved_selections = self
            .unresolved_selections
            .saturating_add(other.unresolved_selections);
        self.unindexed_records = self
            .unindexed_records
            .saturating_add(other.unindexed_records);
        self.failed_pictures = self.failed_pictures.saturating_add(other.failed_pictures);
        self.local_selections = self.local_selections.saturating_add(other.local_selections);
    }
}

// Per codec, shared across tracks. Bound every independent growth dimension:
// one page per sparse ID, one chain per version, and up to three reverse
// links per committed selection. A miss never evicts an earlier selection.
const PAGE_LEN: usize = 256;
type Page = [Option<Selection>; PAGE_LEN];

#[derive(Debug, Clone, Copy)]
struct Limits {
    selections: usize,
    pages: usize,
    chains: u16,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            selections: 1 << 20,
            pages: 1 << 13,
            chains: 1 << 14,
        }
    }
}

/// A one-based key leaves room for the empty page slot without a second
/// allocation for local selections or a second copy after picture commit.
#[derive(Debug, Clone, Copy)]
struct Selection {
    chain: NonZeroU16,
    active: bool,
}

impl Selection {
    fn index(self) -> usize {
        usize::from(self.chain.get() - 1)
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct Selections {
    pages: HashMap<u32, Arc<Page>>,
    chains: SnapshotVec<Arc<ParameterActivation>>,
    keys: HashMap<Arc<ParameterActivation>, NonZeroU16>,
    users: HashMap<ParameterDeclaration, SnapshotVec<SubUnitId>>,
    count: usize,
    limits: Limits,
    pub(super) coverage: ParameterCoverage,
}

fn position(unit: SubUnitId) -> (u32, usize) {
    (unit.0 / PAGE_LEN as u32, unit.0 as usize % PAGE_LEN)
}

impl Selections {
    #[cfg(test)]
    pub(super) fn with_selection_limit(selections: usize) -> Self {
        Self {
            limits: Limits {
                selections,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn lookup(&self, unit: SubUnitId) -> Option<Selection> {
        let (page, offset) = position(unit);
        self.pages.get(&page)?[offset]
    }

    pub(super) fn selection(&self, unit: SubUnitId) -> Option<&ParameterActivation> {
        Some(&self.chains[self.lookup(unit)?.index()])
    }

    pub(super) fn activation(&self, unit: SubUnitId) -> Option<&ParameterActivation> {
        let selected = self.lookup(unit)?;
        selected
            .active
            .then(|| self.chains[selected.index()].as_ref())
    }

    pub(super) fn users(
        &self,
        declaration: ParameterDeclaration,
    ) -> Option<&SnapshotVec<SubUnitId>> {
        self.users.get(&declaration)
    }

    /// The parser supplies the selected IDs. A missing optional VPS and a
    /// known selected VPS whose declaration was lost are different facts.
    pub(super) fn resolve(
        &mut self,
        unit: SubUnitId,
        snapshot: &ParameterSnapshot,
        pps: u8,
        sps: u8,
        vps: Option<u8>,
    ) {
        self.select(unit, snapshot.activation(pps, sps, vps), vps.is_some());
    }

    fn select(&mut self, unit: SubUnitId, chain: ParameterActivation, requires_vps: bool) {
        let (page, offset) = position(unit);
        let existing = self.pages.get(&page);
        // A field may be parsed once for pairing and again for the picture.
        if existing.is_some_and(|p| p[offset].is_some()) {
            return;
        }
        let key = self.keys.get(&chain).copied();
        if self.count >= self.limits.selections
            || (existing.is_none() && self.pages.len() >= self.limits.pages)
            || (key.is_none() && self.chains.len() >= usize::from(self.limits.chains))
        {
            self.coverage.omitted_selections = self.coverage.omitted_selections.saturating_add(1);
            let first = &mut self.coverage.first_omitted_selection;
            *first = Some(first.map_or(unit, |previous| previous.min(unit)));
            return;
        }
        // Charge the whole relation before mutating any table. Once a slice
        // is retained, promoting it and all its reverse links is infallible.
        if chain.pps.is_none() || chain.sps.is_none() || (requires_vps && chain.vps.is_none()) {
            self.coverage.unresolved_selections += 1;
        }
        let chain = key.unwrap_or_else(|| {
            // The preflight above bounds the one-based key by a u16 limit.
            let key = NonZeroU16::new((self.chains.len() + 1) as u16).unwrap();
            let shared = Arc::new(chain);
            self.chains.push(shared.clone());
            self.keys.insert(shared, key);
            key
        });
        let page = self
            .pages
            .entry(page)
            .or_insert_with(|| Arc::new([None; PAGE_LEN]));
        Arc::make_mut(page)[offset] = Some(Selection {
            chain,
            active: false,
        });
        self.count += 1;
        self.coverage.local_selections += 1;
    }

    pub(super) fn activate(&mut self, unit: SubUnitId) {
        let (page, offset) = position(unit);
        let Some(page) = self.pages.get_mut(&page) else {
            return;
        };
        let Some(selected) = page[offset].filter(|selection| !selection.active) else {
            return;
        };
        Arc::make_mut(page)[offset] = Some(Selection {
            active: true,
            ..selected
        });
        self.coverage.local_selections -= 1;
        let chain = &self.chains[selected.index()];
        for owner in [chain.pps, chain.sps, chain.vps].into_iter().flatten() {
            self.users.entry(owner).or_default().push(unit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ParameterKind;

    fn chain(frame: u32) -> ParameterActivation {
        let owner = |kind| ParameterDeclaration {
            frame: FrameId(frame),
            unit: None,
            kind,
            id: 0,
            ordinal: 0,
        };
        ParameterActivation {
            pps: Some(owner(ParameterKind::Pps)),
            sps: Some(owner(ParameterKind::Sps)),
            vps: None,
        }
    }

    #[test]
    fn sparse_reordered_ids_share_chains_and_fork_only_changed_pages() {
        assert_eq!(size_of::<Page>(), 1024);
        let mut selections = Selections::default();
        let a = chain(1);
        let b = chain(2);
        let far = SubUnitId(u32::MAX);
        let first = SubUnitId(255);
        let earlier = SubUnitId(0);
        for unit in [far, first, earlier, first] {
            selections.select(unit, a, false);
        }
        assert_eq!(selections.pages.len(), 2);
        assert_eq!(selections.chains.len(), 1);
        assert_eq!(selections.coverage.local_selections, 3);
        assert!(std::ptr::eq(
            selections.selection(far).unwrap(),
            selections.selection(first).unwrap()
        ));
        selections.activate(far);
        let prefix = selections.clone();
        for unit in [first, earlier, first] {
            selections.activate(unit);
        }
        selections.select(SubUnitId(256), b, false);
        selections.activate(SubUnitId(256));
        assert_eq!(selections.pages.len(), 3);
        assert_eq!(selections.chains.len(), 2);
        assert_eq!(selections.activation(SubUnitId(256)), Some(&b));
        assert!(selections.coverage.is_complete());
        assert_eq!(prefix.coverage.local_selections, 2);
        assert!(prefix.activation(first).is_none());
        assert_eq!(prefix.selection(first), Some(&a));
        assert!(prefix.selection(SubUnitId(256)).is_none());
        assert!(prefix.users(b.pps.unwrap()).is_none());
        for owner in [a.pps.unwrap(), a.sps.unwrap()] {
            assert_eq!(prefix.users(owner).unwrap(), &SnapshotVec::from(vec![far]));
            assert_eq!(
                selections.users(owner).unwrap(),
                &SnapshotVec::from(vec![far, first, earlier])
            );
        }
        let far_page = position(far).0;
        assert!(Arc::ptr_eq(
            &prefix.pages[&far_page],
            &selections.pages[&far_page]
        ));
        assert!(!Arc::ptr_eq(&prefix.pages[&0], &selections.pages[&0]));
    }

    #[test]
    fn each_budget_applies_before_admission_and_preserves_existing_links() {
        let mut selections = Selections {
            limits: Limits {
                selections: 2,
                pages: 1,
                chains: 1,
            },
            ..Default::default()
        };
        let a = chain(1);
        let b = chain(2);
        let first = SubUnitId(0);
        selections.select(first, a, false);
        let prefix = selections.clone();
        for (unit, candidate) in [(SubUnitId(u32::MAX), a), (SubUnitId(1), b)] {
            selections.select(unit, candidate, false);
            selections.activate(unit);
            assert!(selections.selection(unit).is_none());
        }
        assert_eq!(selections.coverage.omitted_selections, 2);
        assert_eq!(
            (
                selections.pages.len(),
                selections.chains.len(),
                selections.keys.len()
            ),
            (1, 1, 1)
        );
        assert!(selections.users(b.pps.unwrap()).is_none());
        let next = SubUnitId(2);
        selections.select(next, a, false);
        selections.select(SubUnitId(3), a, false);
        assert_eq!(selections.coverage.omitted_selections, 3);
        assert_eq!(prefix.coverage.omitted_selections, 0);
        assert_eq!(
            selections.coverage.first_omitted_selection,
            Some(SubUnitId(1))
        );
        assert_eq!(prefix.coverage.first_omitted_selection, None);
        assert!(!selections.coverage.is_complete());
        // A retained local selection can always be promoted at capacity.
        for unit in [first, next] {
            selections.select(unit, a, false);
            selections.activate(unit);
            assert_eq!(selections.activation(unit), Some(&a));
        }
        assert_eq!(selections.coverage.local_selections, 0);
        assert_eq!(selections.coverage.omitted_selections, 3);
        assert_eq!(
            selections.users(a.pps.unwrap()).unwrap(),
            &SnapshotVec::from(vec![first, next])
        );
    }

    #[test]
    fn coverage_preserves_the_lowest_known_ids_across_codecs() {
        let mut combined = ParameterCoverage::default();
        for (record, unit) in [(9, 16), (5, 19)] {
            combined.include(ParameterCoverage {
                omitted_changes: 1,
                first_omitted_change: Some(FrameId(record)),
                omitted_selections: 2,
                first_omitted_selection: Some(SubUnitId(unit)),
                ..Default::default()
            });
        }
        assert!(!combined.changes_complete());
        assert_eq!(combined.omitted_changes, 2);
        assert_eq!(combined.omitted_selections, 4);
        assert_eq!(combined.first_omitted_change, Some(FrameId(5)));
        assert_eq!(combined.first_omitted_selection, Some(SubUnitId(16)));
        assert!(!combined.may_have_missing_declaration(FrameId(4)));
        assert!(combined.may_have_missing_declaration(FrameId(5)));
    }

    #[test]
    fn unobserved_records_limit_negative_lookups_without_counting_unknown_changes() {
        let mut coverage = ParameterCoverage::default();
        for id in [9, 5] {
            coverage.include(ParameterCoverage {
                unobserved_parameter_records: 1,
                first_unobserved_record: Some(FrameId(id)),
                ..Default::default()
            });
        }
        assert!(!coverage.changes_complete());
        assert!(!coverage.is_complete());
        assert_eq!(coverage.unobserved_parameter_records, 2);
        assert_eq!(coverage.first_unobserved_record, Some(FrameId(5)));
        assert_eq!(coverage.omitted_changes, 0);
        assert_eq!(coverage.first_omitted_change, None);
        assert!(!coverage.may_have_missing_declaration(FrameId(4)));
        assert!(coverage.may_have_missing_declaration(FrameId(5)));
        assert!(coverage.may_have_missing_declaration(FrameId(10)));
    }

    #[test]
    fn missing_owners_keep_known_links_without_inventing_a_vps() {
        let mut selections = Selections::default();
        let complete = chain(1);
        let missing = ParameterActivation {
            pps: None,
            ..complete
        };
        for (id, candidate, expects_vps) in [
            (0, complete, false),
            (1, complete, true),
            (2, missing, false),
        ] {
            selections.select(SubUnitId(id), candidate, expects_vps);
            selections.activate(SubUnitId(id));
        }
        assert_eq!(selections.coverage.unresolved_selections, 2);
        assert!(selections.coverage.changes_complete());
        assert!(!selections.coverage.is_complete());
        assert_eq!(selections.activation(SubUnitId(2)), Some(&missing));
        assert_eq!(selections.users(complete.pps.unwrap()).unwrap().len(), 2);
        assert_eq!(selections.users(complete.sps.unwrap()).unwrap().len(), 3);
    }
}
