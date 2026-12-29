//! H.274 §8.35.2. Local declarations apply to actual target pictures.
//! A purpose-wide cancellation has no identifier. Other updates share
//! the same identifier space only when their purposes match.
use super::{PictureTargets, Source};
use crate::VvcLayerId;
use codec_h26x::VvcTextDescriptionSignal;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcTextDescriptionUpdate {
    /// NAL index in the entire physical or selected AU.
    pub nal: usize,
    /// Logical RBSP byte offset of the first payload byte.
    pub rbsp_offset: u32,
    /// Cancellations and omitted strings remain explicit.
    pub signal: VvcTextDescriptionSignal,
    /// False for an update limited to specific subpictures.
    pub whole: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextRecord {
    offset: u32,
    raw: u16,
    kept: u16,
    signal: VvcTextDescriptionSignal,
    whole: bool,
    // Exact identity in this AU only, including extension bits. Used to
    // distinguish repetitions from conflicting replacements on one picture.
    pub(crate) identity: u32,
}

const _: () = assert!(crate::annexb::MAX_ANNEX_B_UNITS <= u16::MAX as usize);
const _: () = assert!(size_of::<TextRecord>() <= 32);

impl TextRecord {
    pub(crate) fn local(self) -> VvcTextDescriptionUpdate {
        self.update(false)
    }

    fn update(self, physical: bool) -> VvcTextDescriptionUpdate {
        VvcTextDescriptionUpdate {
            nal: usize::from(if physical { self.raw } else { self.kept }),
            rbsp_offset: self.offset,
            signal: self.signal,
            whole: self.whole,
        }
    }
}

#[derive(Default)]
pub(super) struct Pending(Vec<(u8, TextRecord)>);

impl Pending {
    // Content::charge_layers bounds expanded entries before this call.
    pub(super) fn insert(
        &mut self,
        mut layers: u64,
        whole: u64,
        source: Source,
        signal: VvcTextDescriptionSignal,
        identity: usize,
    ) {
        while layers != 0 {
            let layer = layers.trailing_zeros() as u8;
            layers &= layers - 1;
            self.0.push((
                layer,
                TextRecord {
                    offset: source.offset,
                    raw: source.raw as u16,
                    kept: source.kept as u16,
                    signal,
                    whole: whole & (1u64 << layer) != 0,
                    identity: identity.try_into().expect("bounded AU identities"),
                },
            ));
        }
    }

    pub(super) fn finish(mut self) -> Groups {
        // Sort only to group related declarations. The source order
        // within a key does not assign precedence to any message.
        self.0.sort_unstable_by_key(|&(layer, e)| {
            (layer, e.signal.purpose, e.signal.id, e.raw, e.offset)
        });
        Groups(
            self.0
                .chunk_by(|a, b| a.0 == b.0)
                .map(|entries| {
                    (
                        entries[0].0,
                        TextGroup(entries.iter().map(|&(_, e)| e).collect()),
                    )
                })
                .collect(),
        )
    }
}

/// No strings or raw payloads are copied into delayed pictures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextGroup(Arc<[TextRecord]>);

impl TextGroup {
    pub(crate) fn records(&self) -> &[TextRecord] {
        &self.0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Groups(Box<[(u8, TextGroup)]>);

impl Groups {
    pub(super) fn get(&self, layer: VvcLayerId) -> Option<&TextGroup> {
        let i = self
            .0
            .binary_search_by_key(&layer.get(), |(id, _)| *id)
            .ok()?;
        Some(&self.0[i].1)
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of_val(self.0.as_ref())
            + self
                .0
                .iter()
                .map(|(_, g)| 2 * size_of::<usize>() + size_of_val(g.0.as_ref()))
                .sum::<usize>()
    }
}

impl PictureTargets {
    pub(in crate::access) fn text_description_updates(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> impl ExactSizeIterator<Item = VvcTextDescriptionUpdate> + '_ {
        let entries = self.text.get(layer).map_or(&[][..], |g| g.0.as_ref());
        entries.iter().map(move |e| e.update(physical))
    }
}
