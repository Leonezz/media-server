//! Rebase sample properties into the output track (§§8.9.2–5, 10.9–10).
//! A fragment-local index, a track default and an explicit run may all
//! identify the same value. Only the resolved value survives clipping.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use mp4_formats::{
    boxes::{
        CleanApertureBox, PixelAspectRatioBox, SampleEntry, SampleGroupDescriptionBox,
        SampleGroupDescriptionEntry, SampleGroupMapping, SampleToGroupBox, SampleToGroupEntry,
    },
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::FullBoxHeader,
};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    inventory::SampleVisualGroups,
};

#[derive(Default)]
pub(super) struct VisualTables {
    samples: u64,
    pairs: HashSet<VisualIndices>,
    ratio: Table<PixelAspectRatioBox>,
    aperture: Table<CleanApertureBox>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct VisualIndices {
    ratio: u32,
    aperture: u32,
}

pub(super) struct PreparedVisual {
    ratio: Assignment<PixelAspectRatioBox>,
    aperture: Assignment<CleanApertureBox>,
}

impl PreparedVisual {
    pub(super) fn indices(&self) -> VisualIndices {
        VisualIndices {
            ratio: self.ratio.index(),
            aperture: self.aperture.index(),
        }
    }
}

impl VisualTables {
    pub(super) fn prepare(
        &self,
        entry: &SampleEntry,
        groups: Option<&SampleVisualGroups>,
    ) -> Mp4AdapterResult<PreparedVisual> {
        let SampleEntry::Av2 {
            pasp, visual_ext, ..
        } = entry
        else {
            unreachable!("AV2 source entry")
        };
        if let Some(kind) = groups.and_then(|g| g.unsupported) {
            return Err(Mp4AdapterError::UnsupportedCodec(format!(
                "AV2 sample requires visual sample group {kind}"
            )));
        }
        let update = PreparedVisual {
            ratio: self.ratio.prepare(
                FourCC::PASR,
                pasp.is_some(),
                groups.and_then(|g| g.pixel_aspect_ratio).map(|p| p.entry),
            )?,
            aperture: self.aperture.prepare(
                FourCC::CASG,
                visual_ext.clap.is_some(),
                groups.and_then(|g| g.clean_aperture).map(|p| p.entry),
            )?,
        };
        let indices = update.indices();
        let mappings =
            usize::from(indices.ratio != 0 || matches!(self.ratio, Table::Grouped { .. }))
                + usize::from(
                    indices.aperture != 0 || matches!(self.aperture, Table::Grouped { .. }),
                );
        if !SampleVisualGroups::within_visit_budget(mappings, self.samples.saturating_add(1))
            || (indices != VisualIndices::default()
                && self.pairs.len() >= SampleVisualGroups::MAX_PAIRS
                && !self.pairs.contains(&indices))
        {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 visual group assignments exceed the flat track budget".into(),
            ));
        }
        Ok(update)
    }

    pub(super) fn commit(&mut self, update: PreparedVisual) {
        let indices = update.indices();
        if indices != VisualIndices::default() {
            self.pairs.insert(indices);
        }
        self.samples += 1;
        self.ratio.commit(update.ratio);
        self.aperture.commit(update.aperture);
    }

    pub(super) fn finish(
        self,
        indices: impl Iterator<Item = VisualIndices> + Clone,
    ) -> (Vec<SampleGroupMapping>, Vec<SampleGroupDescriptionBox>) {
        [
            self.ratio
                .finish(FourCC::PASR, indices.clone().map(|i| i.ratio)),
            self.aperture
                .finish(FourCC::CASG, indices.map(|i| i.aperture)),
        ]
        .into_iter()
        .flatten()
        .unzip()
    }
}

// A fixed sample-entry property precludes that group across the entire
// track, even when the entries themselves are selected in disjoint runs.
#[derive(Default)]
enum Table<T> {
    #[default]
    Empty,
    Fixed,
    Grouped {
        slots: HashMap<T, u32>,
        descriptions: Vec<SampleGroupDescriptionEntry>,
    },
}

enum Assignment<T> {
    Fixed,
    Mapped {
        index: u32,
        insert: Option<(T, SampleGroupDescriptionEntry)>,
    },
}

impl<T> Assignment<T> {
    fn index(&self) -> u32 {
        match self {
            Self::Fixed => 0,
            Self::Mapped { index, .. } => *index,
        }
    }
}

impl<T: Copy + Eq + Hash> Table<T>
where
    SampleGroupDescriptionEntry: TryFrom<T, Error = Mp4FormatError>,
{
    fn prepare(
        &self,
        kind: FourCC,
        fixed: bool,
        value: Option<T>,
    ) -> Mp4AdapterResult<Assignment<T>> {
        let conflict = || {
            Mp4AdapterError::InvalidSampleTable(format!(
                "{kind} conflicts with a fixed visual sample entry property"
            ))
        };
        if fixed {
            if value.is_some() || matches!(self, Self::Grouped { .. }) {
                return Err(conflict());
            }
            return Ok(Assignment::Fixed);
        }
        let Some(value) = value else {
            return Ok(Assignment::Mapped {
                index: 0,
                insert: None,
            });
        };
        let next = match self {
            Self::Fixed => return Err(conflict()),
            Self::Empty => 1,
            Self::Grouped { slots, .. } => {
                if let Some(&index) = slots.get(&value) {
                    return Ok(Assignment::Mapped {
                        index,
                        insert: None,
                    });
                }
                slots.len() + 1
            }
        };
        if next > SampleVisualGroups::max_entries::<T>() {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "{kind} exceeds the flat track description budget"
            )));
        }
        SampleGroupDescriptionBox::check_entry_count(next)?;
        Ok(Assignment::Mapped {
            index: next as u32,
            insert: Some((value, SampleGroupDescriptionEntry::try_from(value)?)),
        })
    }

    fn commit(&mut self, assignment: Assignment<T>) {
        match assignment {
            Assignment::Fixed => *self = Self::Fixed,
            Assignment::Mapped { insert: None, .. } => {}
            Assignment::Mapped {
                index,
                insert: Some((value, entry)),
            } => {
                if matches!(self, Self::Empty) {
                    *self = Self::Grouped {
                        slots: HashMap::new(),
                        descriptions: Vec::new(),
                    };
                }
                let Self::Grouped {
                    slots,
                    descriptions,
                } = self
                else {
                    unreachable!("checked property assignment")
                };
                slots.insert(value, index);
                descriptions.push(entry);
            }
        }
    }

    fn finish(
        self,
        kind: FourCC,
        indices: impl Iterator<Item = u32>,
    ) -> Option<(SampleGroupMapping, SampleGroupDescriptionBox)> {
        let Self::Grouped { descriptions, .. } = self else {
            return None;
        };
        let mut runs: Vec<SampleToGroupEntry> = Vec::new();
        for index in indices {
            if let Some(last) = runs.last_mut()
                && last.group_description_index == index
                && last.sample_count < u32::MAX
            {
                last.sample_count += 1;
            } else {
                runs.push(SampleToGroupEntry {
                    sample_count: 1,
                    group_description_index: index,
                });
            }
        }
        Some((
            SampleGroupMapping::Runs(SampleToGroupBox {
                full_header: FullBoxHeader::new(0, 0),
                grouping_type: kind,
                grouping_type_parameter: None,
                entries: runs,
            }),
            SampleGroupDescriptionBox {
                full_header: FullBoxHeader::new(1, 0),
                grouping_type: kind,
                default_length: Some(descriptions[0].payload.len() as u32),
                default_sample_description_index: None,
                entries: descriptions,
            },
        ))
    }
}
