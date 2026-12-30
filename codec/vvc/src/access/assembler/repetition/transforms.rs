//! H.266 D.12.9 and H.274 §8.26.2. CTI is identified on each actual
//! target layer, not by its carrier. Do not infer the format of an
//! unspecified external conversion from the decoded picture's SPS.
use super::{BpPictures, PictureTargets, Source};
use crate::{VvcChromaFormat, VvcLayerId};
use codec_h26x::VvcDisplayUpdate;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcColourTransformState {
    /// No ordering or composition of different IDs is implied.
    Signalled {
        persistent: bool,
    },
    Cancelled,
    /// A representative subpicture declaration, not a whole-picture claim.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcColourTransformUpdate {
    pub colour_transform_id: u32,
    /// Index in the entire source AU, including other carrier layers.
    pub nal: usize,
    /// Logical payload byte offset within that NAL's RBSP.
    pub rbsp_offset: u32,
    pub state: VvcColourTransformState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    id: u32,
    offset: u32,
    raw: u16,
    kept: u16,
    signal: VvcDisplayUpdate<bool>,
    whole: bool,
}

const _: () = assert!(crate::annexb::MAX_ANNEX_B_UNITS <= u16::MAX as usize);
// Each group is charged to MAX_LAYER_TARGETS before expansion. The DPB
// holds at most one group per delayed picture and one per live or
// retired CLVS (the latter always has a delayed picture). No LUTs here.
const _: () = assert!(size_of::<Entry>() <= 16);

impl Entry {
    fn update(self, physical: bool) -> VvcColourTransformUpdate {
        use VvcColourTransformState::*;
        let state = match (self.whole, self.signal) {
            (false, _) => Unknown,
            (true, VvcDisplayUpdate::Cancelled) => Cancelled,
            (true, VvcDisplayUpdate::Signalled(persistent)) => Signalled { persistent },
        };
        VvcColourTransformUpdate {
            colour_transform_id: self.id,
            nal: usize::from(if physical { self.raw } else { self.kept }),
            rbsp_offset: self.offset,
            state,
        }
    }

    fn persistent(&self) -> bool {
        self.signal == VvcDisplayUpdate::Signalled(true)
    }
}

/// One immutable array per present layer, shared with output and the
/// delayed picture queue. AU expansion is charged by Content::add.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TransformGroup(Arc<[Entry]>);

impl TransformGroup {
    pub(crate) fn updates(&self) -> impl ExactSizeIterator<Item = VvcColourTransformUpdate> + '_ {
        self.0.iter().map(|e| e.update(false))
    }

    /// Keep only the persistent subset of this picture's declarations.
    /// With no whole declaration, a previous whole model may be partially
    /// cancelled. Preserve uncertainty, never a stale full-picture model.
    pub(crate) fn persisted(&self, prior: bool) -> Option<Self> {
        let uncertain = prior && !self.0.iter().any(|e| e.whole);
        if uncertain || self.0.iter().all(Entry::persistent) {
            return Some(self.clone());
        }
        if !self.0.iter().any(Entry::persistent) {
            return None;
        }
        Some(Self(
            self.0.iter().filter(|e| e.persistent()).copied().collect(),
        ))
    }
}

#[derive(Default)]
pub(super) struct Pending {
    eligible: Option<u64>,
    entries: Vec<(u8, Entry)>,
}

impl Pending {
    pub(super) fn layers(&mut self, pictures: Option<&BpPictures<'_>>, mut present: u64) -> u64 {
        *self.eligible.get_or_insert_with(|| {
            let mut eligible = 0;
            while present != 0 {
                let layer = present.trailing_zeros() as u8;
                present &= present - 1;
                // A decoder shall accept and ignore CTI on monochrome.
                // A bare NAL survey does not establish the active format.
                if let Some((format, _)) = pictures.and_then(|p| p.sample_format(layer))
                    && format != VvcChromaFormat::Monochrome
                {
                    eligible |= 1u64 << layer;
                }
            }
            eligible
        })
    }

    pub(super) fn insert(
        &mut self,
        mut layers: u64,
        whole: u64,
        source: Source,
        (id, signal): (u32, VvcDisplayUpdate<bool>),
    ) {
        while layers != 0 {
            let layer = layers.trailing_zeros() as u8;
            layers &= layers - 1;
            self.entries.push((
                layer,
                Entry {
                    id,
                    signal,
                    raw: source.raw as u16,
                    kept: source.kept as u16,
                    offset: source.offset,
                    whole: whole & (1u64 << layer) != 0,
                },
            ));
        }
    }

    pub(super) fn finish(mut self) -> Groups {
        // Equal IDs on intersecting targets were already compared byte
        // for byte. Prefer a complete declaration over any number of
        // subpicture declarations. Never promote their union to whole.
        self.entries.sort_unstable_by_key(|&(layer, e)| {
            (layer, e.id, !e.whole, !e.persistent(), e.raw, e.offset)
        });
        self.entries.dedup_by_key(|(layer, e)| (*layer, e.id));
        Groups(
            self.entries
                .chunk_by(|a, b| a.0 == b.0)
                .map(|chunk| {
                    (
                        chunk[0].0,
                        TransformGroup(chunk.iter().map(|&(_, v)| v).collect()),
                    )
                })
                .collect(),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Groups(Box<[(u8, TransformGroup)]>);

impl Groups {
    pub(super) fn get(&self, layer: VvcLayerId) -> Option<&TransformGroup> {
        let i = self
            .0
            .binary_search_by_key(&layer.get(), |(layer, _)| *layer)
            .ok()?;
        Some(&self.0[i].1)
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of_val(&*self.0)
            + self
                .0
                .iter()
                .map(|(_, group)| 2 * size_of::<usize>() + size_of_val(&*group.0))
                .sum::<usize>()
    }
}

impl PictureTargets {
    pub(in crate::access) fn colour_transforms(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> impl ExactSizeIterator<Item = VvcColourTransformUpdate> + '_ {
        let entries = self
            .transforms
            .get(layer)
            .map_or(&[][..], |group| &*group.0);
        entries.iter().map(move |e| e.update(physical))
    }
}
