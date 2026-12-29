//! H.274 §8.35. Keep the carrier in original coordinates. The decoder's
//! ordered view contains keys and signalled counts, never translated strings.

use super::{VvcPictureId, VvcPictureMetadata, VvcSeiSource};
use crate::ingest::elementary::{AssemblyIndex, FrameSyntax};
use codec_vvc::{
    access::VvcTextDescriptionUpdate,
    output::{VvcTextDescriptionEntry, VvcTextDescriptionsOutput},
};
use std::sync::Arc;

type Output = VvcTextDescriptionsOutput<VvcPictureId>;
type Updates = Arc<[VvcTextUpdate]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcTextUpdate {
    /// Local NAL and RBSP coordinates in the physical or selected AU.
    pub declaration: VvcTextDescriptionUpdate,
    /// Original location, including when C.6 promoted a nested message.
    pub source: Option<VvcSeiSource>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcTextRelease {
    /// Includes uncertain keys. An empty view can be the result of a cancellation.
    Available(Arc<Output>),
    /// The history budget did not admit the changed pages. This is not
    /// equivalent to a cancellation. The local declarations remain indexed.
    Omitted { count: usize },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::ingest::elementary) struct TextGroups {
    physical: Updates,
    selected: Updates,
    released: Option<VvcTextRelease>,
}

impl TextGroups {
    fn capture(
        updates: impl Iterator<Item = VvcTextDescriptionUpdate>,
        origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
    ) -> Updates {
        let mut records: Vec<_> = updates
            .map(|declaration| VvcTextUpdate {
                source: origin((declaration.nal, declaration.rbsp_offset)),
                declaration,
            })
            .collect();
        // The codec groups by purpose and ID. Source lookup uses the
        // selected message position even for a purpose-wide cancellation.
        records.sort_unstable_by_key(VvcTextUpdate::position);
        records.into()
    }

    pub(super) fn physical(
        updates: impl ExactSizeIterator<Item = VvcTextDescriptionUpdate>,
        origin: impl Fn((usize, u32)) -> VvcSeiSource,
    ) -> Option<Box<Self>> {
        (updates.len() != 0).then(|| {
            let physical = Self::capture(updates, |at| Some(origin(at)));
            Box::new(Self {
                selected: physical.clone(),
                physical,
                released: None,
            })
        })
    }

    pub(in crate::ingest::elementary) fn select(
        metadata: &mut Option<Arc<VvcPictureMetadata>>,
        updates: impl ExactSizeIterator<Item = VvcTextDescriptionUpdate>,
        origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
    ) {
        if updates.len() == 0 && metadata.as_ref().is_none_or(|m| m.text.is_none()) {
            return;
        }
        let groups = Arc::make_mut(metadata.get_or_insert_with(Default::default))
            .text
            .get_or_insert_with(Default::default);
        let selected = Self::capture(updates, origin);
        if selected != groups.physical {
            groups.selected = selected;
        }
    }
}

impl VvcTextUpdate {
    fn position(&self) -> (usize, u32) {
        (self.declaration.nal, self.declaration.rbsp_offset)
    }
}

impl VvcPictureMetadata {
    /// Physical updates in this AU, including filtered and partial messages.
    pub fn text_description_updates(&self) -> &[VvcTextUpdate] {
        self.text.as_ref().map_or(&[], |g| &g.physical)
    }

    /// Selected updates retain the original source after sub-bitstream extraction.
    pub fn selected_text_updates(&self) -> &[VvcTextUpdate] {
        self.text.as_ref().map_or(&[], |g| &g.selected)
    }

    /// Effective text keys at this picture's release in output order.
    pub fn text_descriptions(&self) -> Option<&VvcTextRelease> {
        self.text.as_ref()?.released.as_ref()
    }
}

// A single update can replace pages containing many persistent IDs.
// Bound the cumulative cost of distinct snapshots independently of the
// decoder's live-DPB budget. Sharing is detected by allocation identity.
const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub(in crate::ingest::elementary) struct TextHistory {
    bytes: usize,
    previous: imbl::HashMap<u8, Arc<Output>>,
}

impl TextHistory {
    fn retain(&mut self, layer: u8, view: Output) -> VvcTextRelease {
        let charge = view.additional_bytes(self.previous.get(&layer).map(Arc::as_ref));
        if charge > MAX_HISTORY_BYTES - self.bytes {
            return VvcTextRelease::Omitted { count: view.len() };
        }
        self.bytes += charge;
        let shared = Arc::new(view);
        self.previous.insert(layer, shared.clone());
        VvcTextRelease::Available(shared)
    }
}

impl AssemblyIndex {
    pub(in crate::ingest::elementary) fn release_text(&mut self, view: Output) {
        let id = view.id;
        let frame = self.vvc_frame_index(id);
        let FrameSyntax::Vvc { layer, .. } = &self.frames[frame].syntax else {
            unreachable!("released VVC picture")
        };
        let release = self
            .vvc_text
            .get_or_insert_with(Default::default)
            .retain(layer.spatial, view);
        let metadata = self.vvc_metadata_at(frame);
        metadata.text.get_or_insert_with(Default::default).released = Some(release);
    }

    /// Resolve the actual declaration, even when a different PU carried it
    /// or when a following AU triggered the display. No lookup by POC.
    pub fn vvc_text_source(
        &self,
        entry: &VvcTextDescriptionEntry<VvcPictureId>,
    ) -> Option<VvcSeiSource> {
        let source = entry.source;
        let frame = self
            .for_record(source.id.frame)
            .find(|frame| frame.coded.start == source.id.unit.0 as usize)?;
        let FrameSyntax::Vvc { metadata, .. } = &frame.syntax else {
            return None;
        };
        let updates = metadata.as_ref()?.selected_text_updates();
        let index = updates
            .binary_search_by_key(&(source.nal, source.rbsp_offset), VvcTextUpdate::position)
            .ok()?;
        updates[index].source
    }
}

#[test]
fn history_charges_changed_pages_and_keeps_the_last_admitted_view() {
    use crate::{ByteSource, InputOptions, formats::VVC_ANNEX_B, ingest::elementary::assemblies};
    // A persistent declaration on the first picture, then two reuses.
    let stream = include_bytes!("../../../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    let prefix = b"\0\0\0\x01\0\xb9\xdb\x0c\x03\x01\x6d\0en\0Blue\0\x80";
    let bytes = [
        &stream[..315],
        prefix.as_slice(),
        &stream[315..],
        &[0, 0, 0, 1, 0, 0xb1],
    ]
    .concat();
    let session = InputOptions::default()
        .open_source(
            ByteSource::from_bytes("history.vvc", bytes.into()),
            VVC_ANNEX_B,
        )
        .unwrap();
    let index = assemblies(&session).unwrap();
    let view = |i: usize| {
        let FrameSyntax::Vvc {
            metadata: Some(metadata),
            ..
        } = &index.frames()[i].syntax
        else {
            panic!()
        };
        let Some(VvcTextRelease::Available(text)) = metadata.text_descriptions() else {
            panic!()
        };
        text.as_ref().clone()
    };
    let charge = view(0).additional_bytes(None);
    assert!(charge > 0);
    let mut history = TextHistory {
        bytes: MAX_HISTORY_BYTES - charge,
        ..Default::default()
    };
    assert!(matches!(
        history.retain(0, view(0)),
        VvcTextRelease::Available(_)
    ));
    assert_eq!(history.bytes, MAX_HISTORY_BYTES);
    assert_eq!(
        history.retain(1, view(0)),
        VvcTextRelease::Omitted { count: 1 }
    );
    assert!(!history.previous.contains_key(&1));
    assert!(matches!(
        history.retain(0, view(2)),
        VvcTextRelease::Available(_)
    ));
    assert_eq!(history.bytes, MAX_HISTORY_BYTES);
}
