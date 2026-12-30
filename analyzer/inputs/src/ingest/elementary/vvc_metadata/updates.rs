//! Local SEI declarations. C.6 can discard a carrier or promote a nested
//! message. In both views the source points back into the original input.

use super::{VvcPictureMetadata, VvcSeiSource};
use codec_vvc::access::{
    VvcFaceVideoUpdate, VvcHashComponents, VvcNeuralUpdate, VvcParameterSetsInclusionInfo,
    VvcProcessingUpdate, VvcSignedContentUpdate, VvcTextDescriptionUpdate,
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcSeiUpdate<T> {
    /// Local NAL and RBSP coordinates in this view of the AU.
    pub declaration: T,
    /// Original location, including when C.6 promoted a nested message.
    pub source: Option<VvcSeiSource>,
}

pub type VvcTextUpdate = VvcSeiUpdate<VvcTextDescriptionUpdate>;
pub type VvcProcessingDeclaration = VvcSeiUpdate<VvcProcessingUpdate>;
pub type VvcFaceDeclaration = VvcSeiUpdate<VvcFaceVideoUpdate>;
pub type VvcHashDeclaration = VvcSeiUpdate<VvcHashComponents<Arc<[u16]>>>;
pub type VvcInclusionDeclaration = VvcSeiUpdate<VvcParameterSetsInclusionInfo>;
pub type VvcSignedDeclaration = VvcSeiUpdate<VvcSignedContentUpdate>;
pub type VvcNeuralDeclaration = VvcSeiUpdate<VvcNeuralUpdate>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ingest::elementary) struct Updates {
    text: Box<[VvcTextUpdate]>,
    processing: Box<[VvcProcessingDeclaration]>,
    neural: Box<[VvcNeuralDeclaration]>,
    signed: Box<[VvcSignedDeclaration]>,
    face: Box<[VvcFaceDeclaration]>,
    hashes: Box<[VvcHashDeclaration]>,
    inclusion: Option<VvcInclusionDeclaration>,
}

impl Updates {
    pub(in crate::ingest::elementary) fn capture<'a>(
        text: impl Iterator<Item = VvcTextDescriptionUpdate>,
        processing: impl Iterator<Item = VvcProcessingUpdate>,
        neural: impl Iterator<Item = VvcNeuralUpdate>,
        signed: impl Iterator<Item = VvcSignedContentUpdate>,
        face: impl Iterator<Item = VvcFaceVideoUpdate>,
        (inclusion, hashes): (
            VvcParameterSetsInclusionInfo,
            impl Iterator<Item = VvcHashComponents<&'a [u16]>>,
        ),
        origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
    ) -> Option<Arc<Self>> {
        fn annotated<T>(
            declarations: impl Iterator<Item = T>,
            origin: &impl Fn((usize, u32)) -> Option<VvcSeiSource>,
            position: impl Fn(&T) -> (usize, u32),
        ) -> Box<[VvcSeiUpdate<T>]> {
            let mut records = declarations
                .map(|declaration| VvcSeiUpdate {
                    source: origin(position(&declaration)),
                    declaration,
                })
                .collect::<Vec<_>>();
            records.sort_unstable_by_key(|u| position(&u.declaration));
            records.into_boxed_slice()
        }
        let text = annotated(text, &origin, |d| (d.nal, d.rbsp_offset));
        let processing = annotated(processing, &origin, |d| (d.nal, d.rbsp_offset));
        let neural = annotated(neural, &origin, |d| (d.nal, d.rbsp_offset));
        let signed = annotated(signed, &origin, |d| (d.nal, d.rbsp_offset));
        let face = annotated(face, &origin, |d| (d.nal, d.rbsp_offset));
        // Sibling messages in one scalable nesting envelope share the same
        // ID slice. Keep one allocation even when the methods repeat.
        let mut last_ids: Option<(&[u16], Arc<[u16]>)> = None;
        let hashes = annotated(
            hashes.map(|hash| {
                hash.map_subpicture_ids(|ids| {
                    if let Some((previous, saved)) = &last_ids
                        && std::ptr::eq(*previous, ids)
                    {
                        return Arc::clone(saved);
                    }
                    let saved = Arc::from(ids);
                    last_ids = Some((ids, Arc::clone(&saved)));
                    saved
                })
            }),
            &origin,
            |d| (d.nal, d.rbsp_offset),
        );
        let inclusion =
            (inclusion != VvcParameterSetsInclusionInfo::default()).then(|| VvcSeiUpdate {
                source: inclusion.source.and_then(&origin),
                declaration: inclusion,
            });
        if text.is_empty()
            && processing.is_empty()
            && neural.is_empty()
            && signed.is_empty()
            && face.is_empty()
            && hashes.is_empty()
            && inclusion.is_none()
        {
            return None;
        }
        Some(Arc::new(Self {
            text,
            processing,
            neural,
            signed,
            face,
            hashes,
            inclusion,
        }))
    }

    pub(super) fn select(
        metadata: &mut Option<Arc<VvcPictureMetadata>>,
        selected: Option<Arc<Self>>,
    ) {
        if metadata.as_ref().and_then(|m| m.updates.as_ref()) != selected.as_ref() {
            Arc::make_mut(metadata.get_or_insert_with(Default::default)).selected_updates =
                selected;
        }
    }

    /// The message location belongs to the selected AU. Its payload
    /// may have been promoted out of a physical nesting envelope.
    pub(super) fn source(&self, nal: usize, offset: u32) -> Option<VvcSeiSource> {
        fn at<T>(
            items: &[VvcSeiUpdate<T>],
            target: (usize, u32),
            position: impl Fn(&T) -> (usize, u32),
        ) -> Option<VvcSeiSource> {
            let index = items
                .binary_search_by_key(&target, |u| position(&u.declaration))
                .ok()?;
            items[index].source
        }
        let key = (nal, offset);
        at(&self.text, key, |d| (d.nal, d.rbsp_offset))
            .or_else(|| at(&self.neural, key, |d| (d.nal, d.rbsp_offset)))
            .or_else(|| at(&self.face, key, |d| (d.nal, d.rbsp_offset)))
            .or_else(|| at(&self.processing, key, |d| (d.nal, d.rbsp_offset)))
            .or_else(|| at(&self.signed, key, |d| (d.nal, d.rbsp_offset)))
    }
}

impl VvcPictureMetadata {
    /// H.274 §8.8 component declarations in the physical AU, without pixel verification.
    pub fn picture_hash_declarations(&self) -> &[VvcHashDeclaration] {
        self.updates.as_ref().map_or(&[], |g| &g.hashes)
    }

    /// Surviving declarations in selected AU coordinates.
    pub fn selected_picture_hash_declarations(&self) -> &[VvcHashDeclaration] {
        self.selected_updates.as_ref().map_or(&[], |g| &g.hashes)
    }

    /// Physical CLVS assertion and any local H.274 §8.7 declaration.
    pub fn parameter_sets_inclusion(&self) -> Option<VvcInclusionDeclaration> {
        self.updates.as_ref().and_then(|g| g.inclusion)
    }

    pub fn selected_parameter_sets_inclusion(&self) -> Option<VvcInclusionDeclaration> {
        self.selected_updates.as_ref().and_then(|g| g.inclusion)
    }

    pub fn text_description_updates(&self) -> &[VvcTextUpdate] {
        self.updates.as_ref().map_or(&[], |g| &g.text)
    }

    /// Includes C.6 promotions, with original source coordinates.
    pub fn selected_text_updates(&self) -> &[VvcTextUpdate] {
        self.selected_updates.as_ref().map_or(&[], |g| &g.text)
    }

    /// Processing orders and their containers are declarations, not a
    /// choice of post-processing chain or proof of association.
    pub fn processing_updates(&self) -> &[VvcProcessingDeclaration] {
        self.updates.as_ref().map_or(&[], |g| &g.processing)
    }

    /// Physical DSCI, DSCS and DSCV declarations. No signature validation is performed.
    pub fn signed_content_updates(&self) -> &[VvcSignedDeclaration] {
        self.updates.as_ref().map_or(&[], |g| &g.signed)
    }

    pub fn selected_signed_content_updates(&self) -> &[VvcSignedDeclaration] {
        self.selected_updates.as_ref().map_or(&[], |g| &g.signed)
    }

    /// GFV and GEFV suffix messages as recorded, including ignored declarations.
    pub fn face_video_updates(&self) -> &[VvcFaceDeclaration] {
        self.updates.as_ref().map_or(&[], |g| &g.face)
    }

    /// Surviving declarations, with prediction sources in decoding order.
    pub fn selected_face_video_updates(&self) -> &[VvcFaceDeclaration] {
        self.selected_updates.as_ref().map_or(&[], |g| &g.face)
    }

    /// Filter characteristics, activations and cancellations in physical NAL order.
    pub fn neural_updates(&self) -> &[VvcNeuralDeclaration] {
        self.updates.as_ref().map_or(&[], |g| &g.neural)
    }

    /// Declarations remaining after selection. The source is in original coordinates.
    pub fn selected_neural_updates(&self) -> &[VvcNeuralDeclaration] {
        self.selected_updates.as_ref().map_or(&[], |g| &g.neural)
    }

    pub fn selected_processing_updates(&self) -> &[VvcProcessingDeclaration] {
        self.selected_updates
            .as_ref()
            .map_or(&[], |g| &g.processing)
    }
}
