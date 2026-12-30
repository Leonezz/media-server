//! Local SEI declarations. C.6 can discard a carrier or promote a nested
//! message. In both views the source points back into the original input.

use super::{VvcPictureMetadata, VvcSeiSource};
use codec_vvc::access::{VvcProcessingUpdate, VvcTextDescriptionUpdate};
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Updates {
    text: Box<[VvcTextUpdate]>,
    processing: Box<[VvcProcessingDeclaration]>,
}

impl Updates {
    pub(super) fn capture(
        text: impl Iterator<Item = VvcTextDescriptionUpdate>,
        processing: impl Iterator<Item = VvcProcessingUpdate>,
        origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
    ) -> Option<Arc<Self>> {
        let mut text: Vec<_> = text
            .map(|d| VvcSeiUpdate {
                declaration: d,
                source: origin((d.nal, d.rbsp_offset)),
            })
            .collect();
        let mut processing: Vec<_> = processing
            .map(|d| VvcSeiUpdate {
                declaration: d,
                source: origin((d.nal, d.rbsp_offset)),
            })
            .collect();
        if text.is_empty() && processing.is_empty() {
            return None;
        }
        text.sort_unstable_by_key(VvcTextUpdate::position);
        processing.sort_unstable_by_key(|u| (u.declaration.nal, u.declaration.rbsp_offset));
        Some(Arc::new(Self {
            text: text.into_boxed_slice(),
            processing: processing.into_boxed_slice(),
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
}

impl VvcTextUpdate {
    pub(super) fn position(&self) -> (usize, u32) {
        (self.declaration.nal, self.declaration.rbsp_offset)
    }
}

impl VvcPictureMetadata {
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

    pub fn selected_processing_updates(&self) -> &[VvcProcessingDeclaration] {
        self.selected_updates
            .as_ref()
            .map_or(&[], |g| &g.processing)
    }
}
