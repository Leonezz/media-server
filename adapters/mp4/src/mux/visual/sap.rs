//! Convert the selected stream access point memberships to a flat track.
//! Each target gets one run list. All targets share the same descriptions.

use std::collections::BTreeMap;

use codec_av2::assembly::{Av2TemporalAssembler, Av2TemporalUnit};
use mp4_formats::boxes::{Av2SapTarget, SapEntry, SapGroupParameter};

use super::{
    FourCC, FullBoxHeader, Mp4AdapterError, Mp4AdapterResult, SampleGroupDescriptionBox,
    SampleGroupDescriptionEntry, SampleGroupMapping, SampleToGroupBox, SampleToGroupEntry,
    push_run,
};
use crate::{av2::SapScope, inventory::SampleSapGroups};

type Description = (SapEntry, SampleGroupDescriptionEntry);

#[derive(Default)]
pub(super) struct Tables {
    common: Option<SapScope>,
    layered: bool,
    descriptions: Vec<Description>,
    maps: BTreeMap<u32, Series>,
    runs: usize,
}

// An inactive fragment does not need a write per target. Materialize a
// zero run only on the next assignment or when closing the track.
struct Series {
    target: Av2SapTarget,
    explicit: bool,
    end: u32,
    entries: Vec<SampleToGroupEntry>,
}

impl Series {
    fn pad(&mut self, samples: u32) {
        if self.end < samples {
            push_run(&mut self.entries, samples - self.end, 0);
        }
    }
}

struct Assignment {
    key: u32,
    target: Av2SapTarget,
    explicit: bool,
    index: u32,
}

pub(super) struct Update {
    scope: SapScope,
    layered: bool,
    descriptions: Vec<Description>,
    assignments: Vec<Assignment>,
    pub(super) mappings: usize,
    runs: usize,
}

fn invalid(reason: &'static str) -> Mp4AdapterError {
    Mp4AdapterError::InvalidSampleTable(reason.into())
}

impl Tables {
    pub(super) fn prepare(
        &self,
        samples: u32,
        groups: Option<&SampleSapGroups>,
        assembler: &Av2TemporalAssembler,
        unit: &Av2TemporalUnit,
    ) -> Mp4AdapterResult<Update> {
        let current = assembler
            .operating_point_scope(unit)
            .ok_or(Mp4AdapterError::Av2ConfigurationMismatch)?;
        let mut scope = SapScope::new(&current);
        let layered = unit.frames().iter().any(|frame| {
            frame.config().syntax().prefix.max_mlayer_id != 0
                || frame
                    .layer_selection()
                    .is_some_and(|s| s.declares_multiple_streams())
        });
        let mut descriptions = Vec::new();
        let mut assignments = Vec::new();
        let mut mappings = self.maps.len();
        let mut runs = self.runs;
        for group in groups.into_iter().flat_map(SampleSapGroups::iter) {
            let group = group.map_err(|e| invalid(e.reason))?;
            let target = group
                .check_av2(Some(&scope))
                .map_err(|e| invalid(e.reason))?;
            let Some(description) = group.description else {
                continue;
            };
            let target = target.ok_or_else(|| {
                Mp4AdapterError::UnsupportedCodec(
                    "unknown AV2 SAP layer identification method".into(),
                )
            })?;
            // Canonicalize reserved bits for method 0. The source has
            // already checked distinct parameters, including compact maps.
            let key = u32::from(SapGroupParameter::from(target));
            let entry = description.entry;
            // Only six defined types with two dependency values exist.
            let slot = self
                .descriptions
                .iter()
                .chain(&descriptions)
                .position(|(value, _)| *value == entry);
            let index = match slot {
                Some(i) => i + 1,
                None => {
                    descriptions.push((entry, SampleGroupDescriptionEntry::try_from(entry)?));
                    self.descriptions.len() + descriptions.len()
                }
            } as u32;
            match self.maps.get(&key) {
                None => {
                    mappings += 1;
                    runs += usize::from(samples != 0) + 1;
                }
                Some(map) if map.end < samples => runs += 2,
                Some(map)
                    if map
                        .entries
                        .last()
                        .is_none_or(|last| last.group_description_index != index) =>
                {
                    runs += 1
                }
                _ => (),
            }
            assignments.push(Assignment {
                key,
                target,
                explicit: group.parameter.is_some(),
                index,
            });
        }
        // Leave room for one unassigned tail per target.
        if !SampleSapGroups::fits_flat_table(mappings, runs + mappings) {
            return Err(invalid("AV2 SAP mappings exceed the flat track budget"));
        }
        // A fragment mapping becomes track-wide in stbl. Check both a
        // newly introduced identifier against the preceding samples and
        // every old target against this sample, even in a mapping gap.
        if let Some(prior) = &self.common {
            scope.intersect(prior);
        }
        for target in self
            .maps
            .values()
            .map(|m| m.target)
            .chain(assignments.iter().map(|a| a.target))
        {
            scope.check(target).map_err(invalid)?;
        }
        Ok(Update {
            scope,
            layered,
            descriptions,
            assignments,
            mappings,
            runs,
        })
    }

    pub(super) fn commit(&mut self, samples: u32, update: Update) {
        self.common = Some(update.scope);
        self.layered |= update.layered;
        self.descriptions.extend(update.descriptions);
        self.runs = update.runs;
        for a in update.assignments {
            let map = self.maps.entry(a.key).or_insert_with(|| Series {
                target: a.target,
                explicit: false,
                end: 0,
                entries: vec![],
            });
            map.explicit |= a.explicit;
            map.pad(samples);
            push_run(&mut map.entries, 1, a.index);
            map.end = samples + 1;
        }
    }

    pub(super) fn check_finish(&self) -> Mp4AdapterResult<()> {
        if !self.layered
            && self
                .descriptions
                .iter()
                .any(|(entry, _)| entry.dependent_flag)
        {
            return Err(invalid("dependent AV2 SAP requires layered media"));
        }
        Ok(())
    }

    pub(super) fn finish(
        self,
        samples: u32,
        maps: &mut Vec<SampleGroupMapping>,
        descriptions: &mut Vec<SampleGroupDescriptionBox>,
    ) {
        if self.maps.is_empty() {
            return;
        }
        let multiple = self.maps.len() > 1;
        for (key, mut map) in self.maps {
            map.pad(samples);
            let parameter = (multiple || map.explicit).then_some(key);
            maps.push(SampleGroupMapping::Runs(SampleToGroupBox {
                full_header: FullBoxHeader::new(u8::from(parameter.is_some()), 0),
                grouping_type: FourCC::SAP,
                grouping_type_parameter: parameter,
                entries: map.entries,
            }));
        }
        descriptions.push(SampleGroupDescriptionBox {
            full_header: FullBoxHeader::new(1, 0),
            grouping_type: FourCC::SAP,
            default_length: Some(self.descriptions[0].1.payload.len() as u32),
            default_sample_description_index: None,
            entries: self.descriptions.into_iter().map(|(_, e)| e).collect(),
        });
    }
}
