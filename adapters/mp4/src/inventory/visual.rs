//! Bind visual properties in original sample order before filtering or reordering.

mod sap;
pub use sap::{SampleSapDescription, SampleSapGroup, SampleSapGroups, SapGroupError};

use mp4_formats::{
    boxes::{
        CleanApertureBox, PixelAspectRatioBox, SampleEntry, SampleGroupDescriptionBox,
        SampleGroupDescriptionEntry, SampleGroupMapping, SampleTableBox, TrackFragmentBox,
        sample_group::CompactGroupIndex,
    },
    errors::Mp4FormatResult,
    fourcc::FourCC,
};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

// ISO/IEC 14496-12 §§10.9–10.10 and AV2-ISOBMFF §3.3.3. clli and mdcv
// are VisualSampleEntry children, not sample grouping criteria.
const VISUAL: [FourCC; 3] = [FourCC::PASR, FourCC::CASG, FourCC::ILCE];
const FRAGMENT_BASE: u32 = 0x1_0000;
// Bound the cumulative sample visits when an extension supplies many
// independent parameterized mappings for the same criterion.
const MAX_VISUAL_GROUP_VISITS: u64 = 64 * 1024 * 1024;

// Bound table storage independently of sample counts. An empty track can
// still supply track descriptions for future fragments.
const MAX_TABLE_BYTES: usize = 64 * 1024 * 1024;

/// A one-based index in a track or fragment 'sgpd', with its decoded value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualDescription<T> {
    pub fragment_local: bool,
    pub index: u32,
    pub entry: T,
}

/// Simultaneous visual properties for one sample. An unsupported criterion
/// does not discard independent, successfully resolved descriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SampleVisualGroups {
    pub pixel_aspect_ratio: Option<VisualDescription<PixelAspectRatioBox>>,
    pub clean_aperture: Option<VisualDescription<CleanApertureBox>>,
    pub unsupported: Option<FourCC>,
}

impl SampleVisualGroups {
    // A flat copy can combine assignments from many independent fragments.
    // Bound its dictionaries and sample visits just like a single input table.
    pub(crate) const MAX_PAIRS: usize = MAX_TABLE_BYTES
        / (size_of::<Self>() + 2 * size_of::<usize>() + 3 * size_of::<(Selection, Arc<Self>)>());

    pub(crate) const fn max_entries<T>() -> usize {
        MAX_TABLE_BYTES / (4 * size_of::<Option<T>>())
    }

    pub(crate) fn within_visit_budget(mappings: usize, samples: u64) -> bool {
        (mappings as u64).saturating_mul(samples) <= MAX_VISUAL_GROUP_VISITS
    }

    pub fn first_kind(&self) -> FourCC {
        self.unsupported
            .unwrap_or(if self.pixel_aspect_ratio.is_some() {
                FourCC::PASR
            } else {
                FourCC::CASG
            })
    }
}

#[derive(Debug, Clone, Default)]
struct Entries {
    pasr: Arc<[Option<PixelAspectRatioBox>]>,
    casg: Arc<[Option<CleanApertureBox>]>,
}

impl Entries {
    fn load(groups: &[SampleGroupDescriptionBox]) -> Self {
        // Preserve each physical slot, including invalid descriptions.
        // Only a reference to that slot makes the sample unsupported.
        fn table<T>(
            groups: &[SampleGroupDescriptionBox],
            kind: FourCC,
            read: fn(&SampleGroupDescriptionEntry) -> Mp4FormatResult<T>,
        ) -> Arc<[Option<T>]> {
            let Some(group) = groups.iter().find(|g| g.grouping_type == kind) else {
                return Arc::default();
            };
            // Two tables, with room for the temporary conversion buffer.
            if group.entries.len() > SampleVisualGroups::max_entries::<T>() {
                return Arc::default();
            }
            group.entries.iter().map(|e| read(e).ok()).collect()
        }
        Self {
            pasr: table(groups, FourCC::PASR, SampleGroupDescriptionEntry::as_pasr),
            casg: table(groups, FourCC::CASG, SampleGroupDescriptionEntry::as_casg),
        }
    }
}

// §8.9.4 applies the numerical offset only to sbgp and the fragment
// default. A csgp has its own selector, independent of the index width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Location {
    local: bool,
    index: u32,
}

impl Location {
    fn run(index: u32, has_local: bool) -> Option<Self> {
        if index == 0 {
            return None;
        }
        let local = has_local && index >= FRAGMENT_BASE;
        Some(Self {
            local,
            index: if local { index - FRAGMENT_BASE } else { index },
        })
    }

    fn fallback(index: u32, has_local: bool) -> Option<Self> {
        // In a fragment default only, 0x10000 also cancels membership.
        if has_local && index == FRAGMENT_BASE {
            None
        } else {
            Self::run(index, has_local)
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
struct Selection {
    pasr: Option<Location>,
    casg: Option<Location>,
    unsupported: Option<FourCC>,
}

impl Selection {
    fn resolve(self, track: &Entries, local: &Entries) -> SampleVisualGroups {
        fn bind<T: Copy>(
            slot: Option<Location>,
            track: &[Option<T>],
            local: &[Option<T>],
            kind: FourCC,
            unsupported: &mut Option<FourCC>,
        ) -> Option<VisualDescription<T>> {
            let slot = slot?;
            let table = if slot.local { local } else { track };
            let Some(entry) = slot
                .index
                .checked_sub(1)
                .and_then(|n| table.get(n as usize))
                .copied()
                .flatten()
            else {
                unsupported.get_or_insert(kind);
                return None;
            };
            Some(VisualDescription {
                fragment_local: slot.local,
                index: slot.index,
                entry,
            })
        }
        let mut unsupported = self.unsupported;
        SampleVisualGroups {
            pixel_aspect_ratio: bind(
                self.pasr,
                &track.pasr,
                &local.pasr,
                FourCC::PASR,
                &mut unsupported,
            ),
            clean_aperture: bind(
                self.casg,
                &track.casg,
                &local.casg,
                FourCC::CASG,
                &mut unsupported,
            ),
            unsupported,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Descriptions {
    entries: Option<usize>,
    default: u32,
    static_description: bool,
    static_mapping: bool,
    duplicate: bool,
    has_flags: bool,
}

impl Descriptions {
    fn get(groups: &[SampleGroupDescriptionBox], kind: FourCC) -> Self {
        let mut matching = groups.iter().filter(|g| g.grouping_type == kind);
        let Some(group) = matching.next() else {
            return Self::default();
        };
        Self {
            entries: Some(group.entries.len()),
            default: group.default_sample_description_index.unwrap_or_default(),
            static_description: group.static_group_description(),
            static_mapping: group.static_mapping(),
            duplicate: matching.next().is_some(),
            has_flags: group.full_header.flags != 0,
        }
    }
}

/// Track-level descriptions needed by later fragments. AV2 tracks retain
/// the typed SAP entries once, without raw payloads or per-sample allocation.
#[derive(Debug, Default, Clone)]
pub struct VisualGroupDefaults {
    sap: Option<sap::Defaults>,
    descriptions: [Descriptions; VISUAL.len()],
    entries: Entries,
    has_pasp: bool,
    has_clap: bool,
}

impl VisualGroupDefaults {
    pub fn new(table: &SampleTableBox) -> Self {
        let mut defaults = Self {
            descriptions: VISUAL.map(|kind| Descriptions::get(&table.sgpd, kind)),
            entries: Entries::load(&table.sgpd),
            ..Self::default()
        };
        let mut av2 = false;
        for entry in &table.stsd.entries {
            let entry = match entry {
                SampleEntry::PreservedAv2(raw) => raw.entry(),
                other => other,
            };
            av2 |= matches!(entry, SampleEntry::Av2 { .. });
            match entry {
                SampleEntry::Av2 {
                    pasp, visual_ext, ..
                }
                | SampleEntry::Av1 {
                    pasp, visual_ext, ..
                }
                | SampleEntry::Avc {
                    pasp, visual_ext, ..
                }
                | SampleEntry::Hevc {
                    pasp, visual_ext, ..
                }
                | SampleEntry::Vvc {
                    pasp, visual_ext, ..
                }
                | SampleEntry::Vp8 {
                    pasp, visual_ext, ..
                }
                | SampleEntry::Vp9 {
                    pasp, visual_ext, ..
                }
                | SampleEntry::ProRes {
                    pasp, visual_ext, ..
                } => {
                    defaults.has_pasp |= pasp.is_some();
                    defaults.has_clap |= visual_ext.clap.is_some();
                }
                _ => {}
            }
        }
        defaults.sap = av2.then(|| sap::Defaults::new(&table.sgpd));
        defaults
    }

    pub fn samples<'a>(&self, table: &'a SampleTableBox) -> VisualSampleGroups<'a> {
        self.bind(&table.sbgp, None, u64::from(table.stsz.sample_count()))
    }

    pub fn fragment<'a>(&self, traf: &'a TrackFragmentBox) -> VisualSampleGroups<'a> {
        self.bind(&traf.sbgp, Some(&traf.sgpd), super::declared_samples(traf))
    }

    fn bind<'a>(
        &self,
        mappings: &'a [SampleGroupMapping],
        fragment: Option<&[SampleGroupDescriptionBox]>,
        count: u64,
    ) -> VisualSampleGroups<'a> {
        let mut conflict = None;
        let mut groups = Vec::new();
        let mut invalid = None;
        if count == 0 {
            return VisualSampleGroups {
                sap: self
                    .sap
                    .as_ref()
                    .and_then(|sap| sap.bind(mappings, fragment, count, 0)),
                ..VisualSampleGroups::default()
            };
        }
        let mut bytes = 0usize;
        for (i, kind) in VISUAL.into_iter().enumerate() {
            let start = groups.len();
            let descriptions = self.descriptions[i];
            let local = fragment.map(|tables| Descriptions::get(tables, kind));
            let mut matching = mappings
                .iter()
                .filter(|g| g.grouping_type() == kind)
                .peekable();
            let mut parameters = BTreeSet::new();
            loop {
                let mapping = matching.next();
                // Count even inactive subtype mappings. Each can allocate
                // a parameter-set node, even if every run has index zero.
                bytes = bytes.saturating_add(3 * size_of::<(FourCC, Group<'_>)>());
                if bytes > MAX_TABLE_BYTES {
                    invalid.get_or_insert(kind);
                    groups.truncate(start);
                    break;
                }
                // §8.9.2.1 and §8.9.5.3. sbgp and csgp share one
                // namespace. A second table needs a distinct subtype.
                if let Some(table) = mapping
                    && (!parameters.is_empty() || matching.peek().is_some())
                    && !table
                        .grouping_type_parameter()
                        .is_some_and(|key| parameters.insert(key))
                {
                    invalid.get_or_insert(kind);
                    groups.truncate(start);
                    break;
                }
                let group = Group::new(descriptions, local, mapping, count);
                if group.used
                    && ((kind == FourCC::PASR && self.has_pasp)
                        || (kind == FourCC::CASG && self.has_clap))
                {
                    conflict.get_or_insert(kind);
                }
                if group.invalid {
                    invalid.get_or_insert(kind);
                    groups.truncate(start);
                    break;
                } else if group.used {
                    if !SampleVisualGroups::within_visit_budget(groups.len() + 1, count) {
                        invalid.get_or_insert(kind);
                        groups.truncate(start);
                        break;
                    }
                    groups.push((kind, group));
                }
                if matching.peek().is_none() {
                    break;
                }
            }
        }
        let sap = self
            .sap
            .as_ref()
            .and_then(|sap| sap.bind(mappings, fragment, count, groups.len()));
        VisualSampleGroups {
            remaining: count,
            track: self.entries.clone(),
            local: fragment.map(Entries::load).unwrap_or_default(),
            cache: HashMap::new(),
            sap,
            groups,
            conflict,
            invalid,
        }
    }
}

/// One cursor per relevant grouping type. Repeated runs and cycles share
/// immutable values even when the samples are later sorted.
#[derive(Debug, Default)]
pub struct VisualSampleGroups<'a> {
    remaining: u64,
    track: Entries,
    local: Entries,
    cache: HashMap<Selection, Arc<SampleVisualGroups>>,
    sap: Option<sap::Cursor>,
    groups: Vec<(FourCC, Group<'a>)>,
    conflict: Option<FourCC>,
    invalid: Option<FourCC>,
}

impl VisualSampleGroups<'_> {
    /// These combinations are forbidden anywhere in the track, even in
    /// different descriptions (ISO/IEC 14496-12 §§10.9.1 and 10.10.1).
    pub fn track_conflict(&self) -> Option<FourCC> {
        self.conflict
    }

    /// Advance once for every original sample, including damaged or skipped
    /// rows. The cursor is local to a sample table or a single traf.
    pub fn next_sample(&mut self) -> Option<Arc<SampleVisualGroups>> {
        if let Some(sap) = &mut self.sap {
            sap.advance();
        }
        self.remaining = self.remaining.checked_sub(1)?;
        let mut selected = Selection {
            unsupported: self.invalid,
            ..Selection::default()
        };
        for (kind, group) in &mut self.groups {
            let Some(slot) = group.next() else { continue };
            // §§10.9–10.10 define no subtypes. A parameter only affects
            // members of that mapping. Keep unknown interlace data opaque.
            match (
                *kind,
                group
                    .mapping
                    .and_then(SampleGroupMapping::grouping_type_parameter),
            ) {
                (FourCC::PASR, None) => selected.pasr = Some(slot),
                (FourCC::CASG, None) => selected.casg = Some(slot),
                _ => {
                    selected.unsupported.get_or_insert(*kind);
                }
            }
        }
        if selected == Selection::default() {
            return None;
        }
        if let Some(hit) = self.cache.get(&selected) {
            return Some(hit.clone());
        }
        // Two short independent cycles can yield many distinct pairs.
        // Include Arc storage and spare hash capacity. On exhaustion,
        // coalesce new combinations by criterion, at most three more keys.
        let value = selected.resolve(&self.track, &self.local);
        if self.cache.len() >= SampleVisualGroups::MAX_PAIRS {
            selected = Selection {
                unsupported: Some(value.first_kind()),
                ..Selection::default()
            };
            return Some(
                self.cache
                    .entry(selected)
                    .or_insert_with(|| Arc::new(selected.resolve(&self.track, &self.local)))
                    .clone(),
            );
        }
        let value = Arc::new(value);
        self.cache.insert(selected, value.clone());
        Some(value)
    }

    /// First structural SAP failure, including on an empty sample table.
    /// A dangling group index is reported at its referenced samples.
    pub fn sap_error(&self) -> Option<SapGroupError> {
        self.sap.as_ref()?.error()
    }

    /// SAP declarations for the most recent original sample, independent
    /// of the unsupported visual properties returned by [`Self::next_sample`].
    pub fn sample_sap(&self) -> Option<SampleSapGroups> {
        self.sap.as_ref()?.current()
    }
}

#[derive(Debug, Clone, Copy)]
enum Members<'a> {
    Single(u32),
    Cycle(&'a [CompactGroupIndex]),
}

impl Members<'_> {
    fn at(self, offset: u32, has_local: bool) -> Option<Location> {
        match self {
            Self::Single(index) => Location::run(index, has_local),
            Self::Cycle(pattern) => {
                let raw = pattern[offset as usize % pattern.len()];
                let index = raw.sample_group_description_index;
                (index != 0).then_some(Location {
                    local: raw.fragment_local,
                    index,
                })
            }
        }
    }
}

fn invalid_selector(table: &mp4_formats::boxes::CompactSampleToGroupBox, fragment: bool) -> bool {
    if table.index_msb_indicates_fragment_local_description {
        !fragment
    } else {
        table.indices.iter().any(|index| index.fragment_local)
    }
}

#[derive(Debug)]
struct Group<'a> {
    mapping: Option<&'a SampleGroupMapping>,
    used: bool,
    invalid: bool,
    default: Option<Location>,
    has_local: bool,
    run: usize,
    cycle_start: usize,
    current: Option<(u32, Members<'a>)>,
    offset: u32,
}

impl<'a> Group<'a> {
    fn new(
        track: Descriptions,
        fragment: Option<Descriptions>,
        mapping: Option<&'a SampleGroupMapping>,
        count: u64,
    ) -> Self {
        let local = fragment.unwrap_or_default();
        let has_local = local.entries.is_some();
        let default = Location::fallback(
            if has_local {
                local.default
            } else {
                track.default
            },
            has_local,
        );
        let mut invalid = track.duplicate
            || track.default >= FRAGMENT_BASE
            || local.duplicate
            || local.has_flags
            || (has_local
                && (track.static_description
                    || track.entries.is_some_and(|n| n >= FRAGMENT_BASE as usize)))
            || (mapping.is_some()
                && (track.static_mapping || (!has_local && track.entries.is_none())));
        let mut used = false;
        let mut mapped = 0u64;
        match mapping {
            Some(SampleGroupMapping::Runs(table)) => {
                for run in &table.entries {
                    mapped = mapped.saturating_add(u64::from(run.sample_count));
                    used |= run.sample_count != 0 && run.group_description_index != 0;
                }
                // A present sbgp in a traf must cover all its truns (§8.9.4).
                invalid |= fragment.is_some() && mapped != count;
            }
            Some(SampleGroupMapping::Compact(table)) => {
                invalid |= invalid_selector(table, fragment.is_some());
                let mut length = 0usize;
                for pattern in &table.patterns {
                    invalid |= pattern.pattern_length == 0
                        || pattern.sample_count < pattern.pattern_length;
                    mapped = mapped.saturating_add(u64::from(pattern.sample_count));
                    length = length.saturating_add(pattern.pattern_length as usize);
                }
                invalid |= length != table.indices.len();
                used = table
                    .indices
                    .iter()
                    .any(|index| index.sample_group_description_index != 0);
            }
            None => {}
        }
        invalid |= mapped > count;
        used |= mapped < count && default.is_some();
        Self {
            mapping,
            used,
            invalid,
            default,
            has_local,
            run: 0,
            cycle_start: 0,
            current: None,
            offset: 0,
        }
    }

    // Walk one encoded run or compact cycle at a time. The visual property
    // cursor consumes it in order, while SAP keeps the same compressed ranges
    // for lookups after sample reordering. Only called for validated mappings.
    fn next_run(&mut self) -> Option<(u32, Members<'a>)> {
        let run = match self.mapping? {
            SampleGroupMapping::Runs(table) => {
                let run = table.entries.get(self.run)?;
                (
                    run.sample_count,
                    Members::Single(run.group_description_index),
                )
            }
            SampleGroupMapping::Compact(table) => {
                let pattern = table.patterns.get(self.run)?;
                let start = self.cycle_start;
                self.cycle_start += pattern.pattern_length as usize;
                (
                    pattern.sample_count,
                    Members::Cycle(&table.indices[start..self.cycle_start]),
                )
            }
        };
        self.run += 1;
        Some(run)
    }

    fn next(&mut self) -> Option<Location> {
        // A nonzero reference, even a dangling one, requires a visual
        // property. Explicit zero never falls back to the default.
        loop {
            if let Some((count, members)) = self.current
                && self.offset < count
            {
                let index = members.at(self.offset, self.has_local);
                self.offset += 1;
                return index;
            }
            self.current = self.next_run();
            self.offset = 0;
            if self.current.is_none() {
                return self.default;
            }
        }
    }
}
