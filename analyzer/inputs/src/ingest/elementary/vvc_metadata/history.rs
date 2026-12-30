//! Persistent output-order SEI views. Resolve keys through the picture that
//! carried the selected declaration, including promotions from a nested SEI.

use super::{VvcPictureId, VvcPictureMetadata, VvcSeiSource, VvcTextUpdate};
use crate::ingest::elementary::{AssemblyIndex, FrameAssembly, FrameSyntax, SnapshotVec};
use codec_vvc::output::{
    VvcNeuralFilterEntry, VvcNeuralFiltersOutput, VvcTextDescriptionEntry,
    VvcTextDescriptionsOutput,
};
use std::sync::Arc;

type Text = VvcTextDescriptionsOutput<VvcPictureId>;
type Filters = VvcNeuralFiltersOutput<VvcPictureId>;

pub type VvcTextRelease = VvcSeiRelease<Text>;
pub type VvcNeuralRelease = VvcSeiRelease<Filters>;
pub type VvcNeuralEntry = VvcNeuralFilterEntry<VvcPictureId>;
pub type VvcNeuralSource = codec_vvc::output::VvcSeiSource<VvcPictureId>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcSeiRelease<T> {
    /// Includes uncertain keys. An empty view can be the result of a cancellation.
    Available(Arc<T>),
    /// The history budget did not admit the changed pages. This is not
    /// equivalent to a cancellation. The local declarations remain indexed.
    Omitted { count: usize },
}

impl VvcPictureMetadata {
    /// Effective text keys at this picture's release in output order.
    pub fn text_descriptions(&self) -> Option<&VvcTextRelease> {
        self.text.as_deref()
    }

    /// Effective target IDs at output. A declaration never causes model loading.
    pub fn neural_filters(&self) -> Option<&VvcNeuralRelease> {
        self.neural.as_deref()
    }
}

// A single update can replace pages containing many persistent IDs.
// Bound the cumulative cost of distinct snapshots independently of the
// decoder's live-DPB budget. Sharing is detected by allocation identity.
const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub(in crate::ingest::elementary) struct ReleaseHistory {
    bytes: usize,
    text: imbl::HashMap<u8, Arc<Text>>,
    neural: imbl::HashMap<u8, Arc<Filters>>,
}

fn retain<T>(
    bytes: &mut usize,
    previous: &mut imbl::HashMap<u8, Arc<T>>,
    layer: u8,
    count: usize,
    view: T,
    additional_bytes: fn(&T, Option<&T>) -> usize,
) -> VvcSeiRelease<T> {
    let charge = additional_bytes(&view, previous.get(&layer).map(Arc::as_ref));
    if charge > MAX_HISTORY_BYTES - *bytes {
        return VvcSeiRelease::Omitted { count };
    }
    *bytes += charge;
    let shared = Arc::new(view);
    previous.insert(layer, shared.clone());
    VvcSeiRelease::Available(shared)
}

impl ReleaseHistory {
    fn text(&mut self, layer: u8, view: Text) -> VvcTextRelease {
        retain(
            &mut self.bytes,
            &mut self.text,
            layer,
            view.len(),
            view,
            Text::additional_bytes,
        )
    }
    fn neural(&mut self, layer: u8, view: Filters) -> VvcNeuralRelease {
        retain(
            &mut self.bytes,
            &mut self.neural,
            layer,
            view.len(),
            view,
            Filters::additional_bytes,
        )
    }
}

fn selected_metadata(
    frames: &SnapshotVec<FrameAssembly>,
    id: VvcPictureId,
) -> Option<&VvcPictureMetadata> {
    let start = frames.partition_point(|frame| frame.record < id.frame);
    let frame = frames
        .range(start..)
        .take_while(|frame| frame.record == id.frame)
        .find(|frame| frame.coded.start == id.unit.0 as usize)?;
    let FrameSyntax::Vvc { metadata, .. } = &frame.syntax else {
        return None;
    };
    metadata.as_deref()
}

pub(in crate::ingest::elementary) fn neural_source(
    frames: &SnapshotVec<FrameAssembly>,
    source: VvcNeuralSource,
) -> Option<VvcSeiSource> {
    let updates = selected_metadata(frames, source.id)?.selected_neural_updates();
    let index = updates
        .binary_search_by_key(&(source.nal, source.rbsp_offset), |update| {
            (update.declaration.nal, update.declaration.rbsp_offset)
        })
        .ok()?;
    updates[index].source
}

impl AssemblyIndex {
    fn release_position(&self, id: VvcPictureId) -> (usize, u8) {
        let frame = self.vvc_frame_index(id);
        let FrameSyntax::Vvc { layer, .. } = &self.frames[frame].syntax else {
            unreachable!("released VVC picture")
        };
        (frame, layer.spatial)
    }

    pub(in crate::ingest::elementary) fn release_text(&mut self, view: Text) {
        let (frame, layer) = self.release_position(view.id);
        let release = self
            .vvc_history
            .get_or_insert_with(Default::default)
            .text(layer, view);
        self.vvc_metadata_at(frame).text = Some(Box::new(release));
    }

    pub(in crate::ingest::elementary) fn release_neural(&mut self, view: Filters) {
        let (frame, layer) = self.release_position(view.id);
        let release = self
            .vvc_history
            .get_or_insert_with(Default::default)
            .neural(layer, view);
        self.vvc_metadata_at(frame).neural = Some(Box::new(release));
    }

    /// Resolve either a characteristics or an activation source in the physical input.
    pub fn vvc_neural_source(&self, source: VvcNeuralSource) -> Option<VvcSeiSource> {
        neural_source(&self.frames, source)
    }

    /// Resolve the actual declaration, even when a different PU carried it
    /// or when a following AU triggered the display. No lookup by POC.
    pub fn vvc_text_source(
        &self,
        entry: &VvcTextDescriptionEntry<VvcPictureId>,
    ) -> Option<VvcSeiSource> {
        let source = entry.source;
        let updates = selected_metadata(&self.frames, source.id)?.selected_text_updates();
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
    let mut history = ReleaseHistory {
        bytes: MAX_HISTORY_BYTES - charge,
        ..Default::default()
    };
    assert!(matches!(
        history.text(0, view(0)),
        VvcTextRelease::Available(_)
    ));
    assert_eq!(history.bytes, MAX_HISTORY_BYTES);
    assert_eq!(
        history.text(1, view(0)),
        VvcTextRelease::Omitted { count: 1 }
    );
    assert!(!history.text.contains_key(&1));
    assert!(matches!(
        history.text(0, view(2)),
        VvcTextRelease::Available(_)
    ));
    assert_eq!(history.bytes, MAX_HISTORY_BYTES);
}
