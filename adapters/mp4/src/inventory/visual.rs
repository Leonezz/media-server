//! Sample-group membership for visual properties that a sample-entry-only
//! export cannot reproduce. Resolve in sample order before any reordering.

use mp4_formats::{
    boxes::{
        SampleEntry, SampleGroupDescriptionBox, SampleGroupMapping, SampleTableBox,
        TrackFragmentBox,
    },
    fourcc::FourCC,
};
use std::collections::BTreeSet;

// ISO/IEC 14496-12 §§10.9–10.10 and AV2-ISOBMFF §3.3.3. clli and mdcv
// are VisualSampleEntry children, not sample grouping criteria.
const VISUAL: [FourCC; 3] = [FourCC::PASR, FourCC::CASG, FourCC::ILCE];
const FRAGMENT_BASE: u32 = 0x1_0000;
// Bound the cumulative sample visits when an extension supplies many
// independent parameterized mappings for the same criterion.
const MAX_VISUAL_GROUP_VISITS: u64 = 64 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy)]
struct Descriptions {
    entries: Option<usize>,
    default: u32,
    static_description: bool,
    static_mapping: bool,
    duplicate: bool,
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
        }
    }
}

/// Track-level descriptions needed by later fragments. No raw group
/// payload or per-sample allocation is retained.
#[derive(Debug, Default, Clone, Copy)]
pub struct VisualGroupDefaults {
    descriptions: [Descriptions; VISUAL.len()],
    has_pasp: bool,
    has_clap: bool,
}

impl VisualGroupDefaults {
    pub fn new(table: &SampleTableBox) -> Self {
        let mut defaults = Self {
            descriptions: VISUAL.map(|kind| Descriptions::get(&table.sgpd, kind)),
            ..Self::default()
        };
        for entry in &table.stsd.entries {
            let entry = match entry {
                SampleEntry::PreservedAv2(raw) => raw.entry(),
                other => other,
            };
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
                groups,
                conflict,
                invalid,
            };
        }
        for (i, kind) in VISUAL.into_iter().enumerate() {
            let descriptions = self.descriptions[i];
            let local = fragment.map(|tables| Descriptions::get(tables, kind));
            let mut matching = mappings
                .iter()
                .filter(|g| g.grouping_type() == kind)
                .peekable();
            let mut parameters = BTreeSet::new();
            loop {
                let mapping = matching.next();
                // §8.9.2.1 and §8.9.5.3. sbgp and csgp share one
                // namespace. A second table needs a distinct subtype.
                if let Some(table) = mapping
                    && (!parameters.is_empty() || matching.peek().is_some())
                    && !table
                        .grouping_type_parameter()
                        .is_some_and(|key| parameters.insert(key))
                {
                    invalid.get_or_insert(kind);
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
                } else if group.used {
                    if (groups.len() as u64 + 1).saturating_mul(count) > MAX_VISUAL_GROUP_VISITS {
                        invalid.get_or_insert(kind);
                        break;
                    }
                    groups.push((kind, group));
                }
                if matching.peek().is_none() {
                    break;
                }
            }
        }
        VisualSampleGroups {
            groups,
            conflict,
            invalid,
        }
    }
}

/// One cursor per relevant grouping type. Indexing an invalid descriptor
/// is just as unsafe for export as dropping a known, active one.
#[derive(Debug)]
pub struct VisualSampleGroups<'a> {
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
    pub fn next_sample(&mut self) -> Option<FourCC> {
        let mut first = self.invalid;
        for (kind, group) in &mut self.groups {
            if group.next() {
                first.get_or_insert(*kind);
            }
        }
        first
    }
}

#[derive(Debug)]
struct Group<'a> {
    mapping: Option<&'a SampleGroupMapping>,
    used: bool,
    invalid: bool,
    default: bool,
    run: usize,
    offset: u32,
    cycle_start: usize,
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
        // §8.9.4. A local declaration replaces the track default. Both
        // 0 and 0x10000 can explicitly remove that default in a fragment.
        let default = if has_local {
            !matches!(local.default, 0 | FRAGMENT_BASE)
        } else {
            track.default != 0
        };
        let mut invalid = track.duplicate
            || local.duplicate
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
        used |= mapped < count && default;
        Self {
            mapping,
            used,
            invalid,
            default,
            run: 0,
            offset: 0,
            cycle_start: 0,
        }
    }

    fn next(&mut self) -> bool {
        // Explicit zero means no group even in the presence of a default.
        // Any nonzero index needs a resolved property, including a dangling
        // reference. Never silently substitute the track's static metadata.
        match self.mapping {
            Some(SampleGroupMapping::Runs(table)) => {
                while let Some(run) = table.entries.get(self.run) {
                    if self.offset < run.sample_count {
                        self.offset += 1;
                        return run.group_description_index != 0;
                    }
                    self.run += 1;
                    self.offset = 0;
                }
                self.default
            }
            Some(SampleGroupMapping::Compact(table)) => {
                let Some(pattern) = table.patterns.get(self.run) else {
                    return self.default;
                };
                let index = self.cycle_start + (self.offset % pattern.pattern_length) as usize;
                self.offset += 1;
                if self.offset == pattern.sample_count {
                    self.cycle_start += pattern.pattern_length as usize;
                    self.run += 1;
                    self.offset = 0;
                }
                table.indices[index].sample_group_description_index != 0
            }
            None => self.default,
        }
    }
}
