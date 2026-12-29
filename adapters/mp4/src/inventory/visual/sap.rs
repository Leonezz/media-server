//! ISO/IEC 14496-12 §§8.9 and 10.6. Bind declarations in sample order.
//! The consumer interprets the parameter using the active sample entry.

use super::{Descriptions, FRAGMENT_BASE, FourCC, Group, MAX_VISUAL_GROUP_VISITS, Members};
use mp4_formats::boxes::{
    SampleGroupDescriptionBox, SampleGroupMapping, SapEntry, SapGroupParameter,
    sample_group::CompactGroupIndex,
};
use std::{collections::BTreeSet, fmt, sync::Arc};

/// Index in the original `sgpd` or combined `sbgp` / `csgp` box list, zero-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SapGroupError {
    pub box_type: FourCC,
    pub index: usize,
    pub reason: &'static str,
}

type Origin = (FourCC, usize);

fn error((box_type, index): Origin, reason: &'static str) -> SapGroupError {
    SapGroupError {
        box_type,
        index,
        reason,
    }
}

/// A resolved one-based index in the selected description table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleSapDescription {
    pub fragment_local: bool,
    pub index: u32,
    pub entry: SapEntry,
}

/// An explicit zero or an unmapped tail without a default has no description.
/// The parameter still identifies a target for this sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleSapGroup {
    /// Mapping box type and zero-based ordinal in the combined mapping list.
    /// Absent for a description default without an explicit mapping box.
    pub mapping: Option<(FourCC, usize)>,
    pub parameter: Option<SapGroupParameter>,
    pub description: Option<SampleSapDescription>,
}

/// A reorderable position in a shared set of compressed SAP mappings.
/// Membership is descriptive and never changes the sample's sync status.
#[derive(Clone, PartialEq, Eq)]
pub struct SampleSapGroups {
    maps: Arc<[Result<Mapping, SapGroupError>]>,
    sample: u64,
}

impl fmt::Debug for SampleSapGroups {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SampleSapGroups")
            .field("sample", &self.sample)
            .field("mappings", &self.maps.len())
            .finish()
    }
}

impl SampleSapGroups {
    /// Look up each mapping independently in wire order, including non-membership.
    pub fn iter(
        &self,
    ) -> impl ExactSizeIterator<Item = Result<SampleSapGroup, SapGroupError>> + '_ {
        self.maps.iter().map(|map| match map {
            Ok(map) => map.at(self.sample),
            Err(err) => Err(*err),
        })
    }
}

#[derive(Debug)]
pub(super) struct Cursor {
    maps: Arc<[Result<Mapping, SapGroupError>]>,
    position: u64,
    count: u64,
}

impl Cursor {
    pub(super) fn advance(&mut self) {
        self.position = self.position.saturating_add(1);
    }

    pub(super) fn error(&self) -> Option<SapGroupError> {
        self.maps.iter().find_map(|m| m.as_ref().err().copied())
    }

    pub(super) fn current(&self) -> Option<SampleSapGroups> {
        let sample = self.position.checked_sub(1)?;
        (sample < self.count).then(|| SampleSapGroups {
            maps: self.maps.clone(),
            sample,
        })
    }
}

#[derive(Debug, Clone)]
pub(super) struct Defaults(Result<Option<DescriptionsTable>, SapGroupError>);

#[derive(Debug, Clone)]
struct DescriptionsTable {
    origin: Origin,
    info: Descriptions,
    entries: Arc<[SapEntry]>,
}

// Account for compressed indices as well as the mapping headers. A table
// with many zero-length runs must not bypass the per-sample visit limit.
const MAX_TABLE_BYTES: usize = 64 * 1024 * 1024;

impl DescriptionsTable {
    fn load(
        boxes: &[SampleGroupDescriptionBox],
        local: bool,
    ) -> Result<Option<Self>, SapGroupError> {
        let mut matching = boxes
            .iter()
            .enumerate()
            .filter(|(_, d)| d.grouping_type == FourCC::SAP);
        let Some((index, table)) = matching.next() else {
            return Ok(None);
        };
        let origin = (FourCC::SGPD, index);
        if let Some((duplicate, _)) = matching.next() {
            return Err(error(
                (FourCC::SGPD, duplicate),
                "duplicate SAP description table",
            ));
        }
        if local && table.full_header.flags != 0 {
            return Err(error(origin, "fragment SAP description flags must be zero"));
        }
        let info = Descriptions::get(boxes, FourCC::SAP);
        if !local && (info.default >= FRAGMENT_BASE || info.default as usize > table.entries.len())
        {
            return Err(error(origin, "invalid track SAP default index"));
        }
        if table.entries.len() > MAX_TABLE_BYTES / size_of::<SapEntry>() {
            return Err(error(origin, "SAP description budget exceeded"));
        }
        let entries = table
            .entries
            .iter()
            .map(|entry| {
                entry
                    .as_sap()
                    .map_err(|_| error(origin, "invalid SAP description entry"))
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(Self {
            origin,
            info,
            entries,
        }))
    }
}

struct Tables<'a> {
    track: Option<&'a DescriptionsTable>,
    local: Option<&'a DescriptionsTable>,
}

impl Tables<'_> {
    fn lookup(&self, fragment_local: bool, index: u32) -> Option<SampleSapDescription> {
        let table = if fragment_local {
            self.local
        } else {
            self.track
        }?;
        let entry = *table.entries.get(index.checked_sub(1)? as usize)?;
        Some(SampleSapDescription {
            fragment_local,
            index,
            entry,
        })
    }

    fn default_entry(&self) -> Result<Option<SampleSapDescription>, SapGroupError> {
        let Some(table) = self.local.or(self.track) else {
            return Ok(None);
        };
        let index = table.info.default;
        if matches!(index, 0 | FRAGMENT_BASE) {
            return Ok(None);
        }
        self.run(index)
            .map(Some)
            .ok_or_else(|| error(table.origin, "invalid SAP default index"))
    }

    // §8.9.4 applies the numerical offset only to sbgp and the fragment
    // default. A csgp has its own selector, independent of the index width.
    fn run(&self, index: u32) -> Option<SampleSapDescription> {
        if self.local.is_some() && index >= FRAGMENT_BASE {
            self.lookup(true, index - FRAGMENT_BASE)
        } else {
            self.lookup(false, index)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Assignment {
    None,
    Entry(SampleSapDescription),
    Invalid,
}

impl Assignment {
    fn resolve(index: CompactGroupIndex, compact: bool, tables: &Tables<'_>) -> Self {
        let raw = index.sample_group_description_index;
        if raw == 0 {
            return Self::None;
        }
        let entry = if compact {
            tables.lookup(index.fragment_local, raw)
        } else {
            tables.run(raw)
        };
        entry.map_or(Self::Invalid, Self::Entry)
    }
}

/// Exclusive sample and cycle ends. Store each encoded cycle once.
#[derive(Debug, PartialEq, Eq)]
struct End {
    sample: u64,
    cycle: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct Mapping {
    origin: Option<Origin>,
    parameter: Option<SapGroupParameter>,
    fallback: Option<SampleSapDescription>,
    ends: Vec<End>,
    cycles: Vec<Assignment>,
}

impl Mapping {
    fn bind_runs(
        mut self,
        mut group: Group<'_>,
        tables: &Tables<'_>,
        origin: Origin,
    ) -> Result<Self, SapGroupError> {
        let mut end = 0;
        while let Some((length, members)) = group.next_run() {
            let n = match members {
                Members::Single(_) => 1,
                Members::Cycle(cycle) => cycle.len(),
            };
            for i in 0..n {
                let value =
                    Assignment::resolve(members.at(i as u32), origin.0 == FourCC::CSGP, tables);
                // No sample can carry a diagnostic for a zero-count sbgp run.
                // Its index must still be in the range defined by §8.9.2.3.
                if length == 0 && value == Assignment::Invalid {
                    return Err(error(origin, "invalid SAP index in an empty run"));
                }
                self.cycles.push(value);
            }
            end += u64::from(length);
            self.ends.push(End {
                sample: end,
                cycle: self.cycles.len(),
            });
        }
        Ok(self)
    }

    fn at(&self, sample: u64) -> Result<SampleSapGroup, SapGroupError> {
        let n = self.ends.partition_point(|end| end.sample <= sample);
        let description = if let Some(end) = self.ends.get(n) {
            let start = if n == 0 {
                &End {
                    sample: 0,
                    cycle: 0,
                }
            } else {
                &self.ends[n - 1]
            };
            let cycle = &self.cycles[start.cycle..end.cycle];
            let offset = (sample - start.sample) % cycle.len() as u64;
            match cycle[offset as usize] {
                Assignment::None => None,
                Assignment::Entry(description) => Some(description),
                Assignment::Invalid => {
                    return Err(error(
                        self.origin.expect("encoded SAP mapping"),
                        "SAP description index out of range",
                    ));
                }
            }
        } else {
            self.fallback
        };
        Ok(SampleSapGroup {
            mapping: self.origin,
            parameter: self.parameter,
            description,
        })
    }
}

impl Defaults {
    pub(super) fn new(boxes: &[SampleGroupDescriptionBox]) -> Self {
        Self(DescriptionsTable::load(boxes, false))
    }

    pub(super) fn bind(
        &self,
        mappings: &[SampleGroupMapping],
        fragment: Option<&[SampleGroupDescriptionBox]>,
        count: u64,
        visual_groups: usize,
    ) -> Option<Cursor> {
        let maps = match self.compile(mappings, fragment, count, visual_groups) {
            Ok(maps) if maps.is_empty() => return None,
            Ok(maps) => maps,
            Err(err) => vec![Err(err)],
        };
        Some(Cursor {
            maps: maps.into(),
            count,
            position: 0,
        })
    }

    fn compile(
        &self,
        mappings: &[SampleGroupMapping],
        fragment: Option<&[SampleGroupDescriptionBox]>,
        count: u64,
        visual_groups: usize,
    ) -> Result<Vec<Result<Mapping, SapGroupError>>, SapGroupError> {
        let track = self.0.as_ref().map_err(|err| *err)?.as_ref();
        let local = DescriptionsTable::load(fragment.unwrap_or_default(), true)?;
        let tables = Tables {
            track,
            local: local.as_ref(),
        };
        let track_info = track.map_or_else(Descriptions::default, |t| t.info);
        if let Some(table) = &local {
            if track_info.static_description {
                return Err(error(
                    table.origin,
                    "static track forbids fragment SAP descriptions",
                ));
            }
            if track_info
                .entries
                .is_some_and(|n| n >= FRAGMENT_BASE as usize)
            {
                return Err(error(
                    table.origin,
                    "ambiguous track and fragment SAP indices",
                ));
            }
        }
        let fallback = tables.default_entry()?;
        let mut matching = mappings
            .iter()
            .enumerate()
            .filter(|(_, g)| g.grouping_type() == FourCC::SAP)
            .peekable();
        if matching.peek().is_none() {
            let Some(description) = fallback else {
                return Ok(vec![]);
            };
            if !within_visits(count, visual_groups, 1) {
                let table = tables.local.or(track).expect("resolved SAP default");
                return Err(error(table.origin, "SAP sample visit budget exceeded"));
            }
            return Ok(vec![Ok(Mapping {
                origin: None,
                parameter: None,
                fallback: Some(description),
                ends: vec![],
                cycles: vec![],
            })]);
        }
        let local_info = fragment.map(|_| {
            local
                .as_ref()
                .map_or_else(Descriptions::default, |d| d.info)
        });
        let mut maps = Vec::new();
        let mut parameters = BTreeSet::new();
        let mut bytes = 0usize;
        while let Some((index, mapping)) = matching.next() {
            let (kind, runs, indices) = match mapping {
                SampleGroupMapping::Runs(table) => {
                    (FourCC::SBGP, table.entries.len(), table.entries.len())
                }
                SampleGroupMapping::Compact(table) => {
                    (FourCC::CSGP, table.patterns.len(), table.indices.len())
                }
            };
            let origin = (kind, index);
            if !within_visits(count, visual_groups, maps.len() + 1) {
                return Err(error(origin, "SAP sample visit budget exceeded"));
            }
            // Include the temporary parameter set and the mapping array
            // while transferring it to shared storage.
            bytes = bytes
                .saturating_add(3 * size_of::<Result<Mapping, SapGroupError>>())
                .saturating_add(runs.saturating_mul(size_of::<End>()))
                .saturating_add(indices.saturating_mul(size_of::<Assignment>()));
            if bytes > MAX_TABLE_BYTES {
                return Err(error(origin, "SAP mapping budget exceeded"));
            }
            let parameter = mapping.sap_parameter();
            // §§8.9.2.1, 8.9.5.3 and 10.6.1. Do not let reserved bits
            // distinguish two mappings that would both serialize as zero.
            if (!maps.is_empty() || matching.peek().is_some())
                && !parameter.is_some_and(|p| {
                    let key = if p.layer_id_method_idc() == 0 {
                        0
                    } else {
                        u32::from(p)
                    };
                    parameters.insert(key)
                })
            {
                maps.push(Err(error(
                    origin,
                    "missing or duplicate SAP grouping parameter",
                )));
                continue;
            }
            if let SampleGroupMapping::Compact(table) = mapping
                && (if table.index_msb_indicates_fragment_local_description {
                    fragment.is_none()
                } else {
                    table.indices.iter().any(|v| v.fragment_local)
                })
            {
                maps.push(Err(error(origin, "invalid fragment-local SAP selector")));
                continue;
            }
            let group = Group::new(track_info, local_info, Some(mapping), count);
            if group.invalid {
                let reason = if track_info.static_mapping {
                    "static track forbids explicit SAP mappings"
                } else if track.is_none() && local.is_none() {
                    "missing SAP description table"
                } else {
                    "invalid SAP mapping or sample coverage"
                };
                maps.push(Err(error(origin, reason)));
                continue;
            }
            let bound = Mapping {
                origin: Some(origin),
                parameter,
                fallback,
                ends: Vec::with_capacity(runs),
                cycles: Vec::with_capacity(indices),
            };
            maps.push(bound.bind_runs(group, &tables, origin));
        }
        Ok(maps)
    }
}

fn within_visits(count: u64, visual: usize, sap: usize) -> bool {
    count.saturating_mul(visual.saturating_add(sap) as u64) <= MAX_VISUAL_GROUP_VISITS
}
