//! Persistent output-order SEI views. Resolve keys through the picture that
//! carried the selected declaration, including promotions from a nested SEI.

use super::{VvcPictureId, VvcPictureMetadata, VvcSeiSource};
use crate::ingest::elementary::{AssemblyIndex, FrameAssembly, FrameSyntax, SnapshotVec};
use codec_vvc::output::{
    VvcFaceVideoOutput, VvcFaceVideoRole, VvcNeuralFilterEntry, VvcNeuralFiltersOutput,
    VvcTextDescriptionsOutput,
};
use std::sync::Arc;

type Text = VvcTextDescriptionsOutput<VvcPictureId>;
type Filters = VvcNeuralFiltersOutput<VvcPictureId>;

pub type VvcTextRelease = VvcSeiRelease<Arc<Text>>;
pub type VvcNeuralRelease = VvcSeiRelease<Arc<Filters>>;
pub type VvcFaceRelease = VvcSeiRelease<Arc<[VvcFaceInstance]>>;
pub type VvcNeuralEntry = VvcNeuralFilterEntry<VvcPictureId>;
pub type VvcMessageReference = codec_vvc::output::VvcSeiSource<VvcPictureId>;

/// One GFV instance at output time, in original recording coordinates.
/// The previous base in decoding order can belong to a different picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcFaceInstance {
    pub gfv_id: u32,
    pub gfv_cnt: u16,
    pub role: VvcFaceVideoRole,
    pub source: Option<VvcSeiSource>,
    pub base: Option<VvcSeiSource>,
    pub fusion: Option<VvcSeiSource>,
    pub translator: Option<VvcSeiSource>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcSeiRelease<T> {
    /// Includes uncertain keys. An empty view can be the result of a cancellation.
    Available(T),
    /// The history budget did not admit the release. This is not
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

    /// Unique GFV instances for this released picture, in signalling order.
    pub fn face_video(&self) -> Option<&VvcFaceRelease> {
        self.face.as_deref()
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
) -> VvcSeiRelease<Arc<T>> {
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
    fn faces(&mut self, views: impl ExactSizeIterator<Item = VvcFaceInstance>) -> VvcFaceRelease {
        let count = views.len();
        let charge = count.saturating_mul(size_of::<VvcFaceInstance>());
        if charge > MAX_HISTORY_BYTES - self.bytes {
            return VvcFaceRelease::Omitted { count };
        }
        self.bytes += charge;
        VvcFaceRelease::Available(views.collect())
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

pub(in crate::ingest::elementary) fn message_source(
    frames: &SnapshotVec<FrameAssembly>,
    source: VvcMessageReference,
) -> Option<VvcSeiSource> {
    selected_metadata(frames, source.id)?
        .selected_updates
        .as_ref()?
        .source(source.nal, source.rbsp_offset)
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
    pub(in crate::ingest::elementary) fn release_faces(
        &mut self,
        instances: &[VvcFaceVideoOutput<VvcPictureId>],
    ) {
        // The DPB releases each picture once, with all its instances
        // contiguous. Charge the compact view before resolving sources.
        for group in instances.chunk_by(|a, b| a.source.id == b.source.id) {
            let (frame, _) = self.release_position(group[0].source.id);
            let budget = self.vvc_history.get_or_insert_with(Default::default);
            let resolve = |s| message_source(&self.frames, s);
            let release = budget.faces(group.iter().map(|e| VvcFaceInstance {
                gfv_id: e.gfv_id,
                gfv_cnt: e.gfv_cnt,
                role: e.role,
                source: resolve(e.source),
                base: e.base.and_then(resolve),
                fusion: e.fusion.and_then(resolve),
                translator: e.translator.and_then(resolve),
            }));
            self.vvc_metadata_at(frame).face = Some(Box::new(release));
        }
    }

    /// Resolve the original declaration even when another AU triggered
    /// the display. Equal POC values do not identify a source picture.
    pub fn vvc_message_source(&self, source: VvcMessageReference) -> Option<VvcSeiSource> {
        message_source(&self.frames, source)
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

#[test]
fn face_history_rejects_whole_pictures_before_resolving_sources() {
    let remaining = 2 * size_of::<VvcFaceInstance>();
    let mut history = ReleaseHistory {
        bytes: MAX_HISTORY_BYTES - remaining,
        ..Default::default()
    };
    assert_eq!(
        history.faces((0..3).map(|_| panic!("over-budget lookup"))),
        VvcFaceRelease::Omitted { count: 3 }
    );
    assert_eq!(history.bytes, MAX_HISTORY_BYTES - remaining);
    let release = history.faces((0..2).map(|gfv_id| VvcFaceInstance {
        gfv_id,
        gfv_cnt: 0,
        role: VvcFaceVideoRole::Driving,
        source: None,
        base: None,
        translator: None,
        fusion: None,
    }));
    assert!(matches!(release,VvcFaceRelease::Available(items) if items.len()==2));
    assert_eq!(history.bytes, MAX_HISTORY_BYTES);
}
