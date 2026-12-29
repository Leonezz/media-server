//! H.274 §8.18 annotated regions. The wire records updates in order.
//! Inference from prior output and the cropped picture bounds of H.266
//! §D.12.7 require context outside this payload.
use super::text::{Text, TextCursor};
use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

/// H.274 §8.18.2. Only these properties must agree across a CVS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcRegionFormat {
    pub occluded: bool,
    pub partial_present: bool,
    pub confidence_bits: Option<u8>,
}

/// Message-local requirements that survive optional detail omission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcRegionSummary {
    pub format: VvcRegionFormat,
    /// Minimum cropped dimensions in SubWidthC and SubHeightC units.
    /// (0, 0) when no new boxes are signalled.
    pub minimum_size: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcAnnotatedRegionsRef<'a> {
    Cancelled,
    Detail(&'a VvcAnnotatedRegions),
    Summary(VvcRegionSummary),
}

impl VvcAnnotatedRegionsRef<'_> {
    pub fn summary(self) -> Option<VvcRegionSummary> {
        match self {
            Self::Cancelled => None,
            Self::Detail(v) => Some(v.summary()),
            Self::Summary(s) => Some(s),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "annotated_regions", spec = media_standards::H274_V4, syntax = "8.18.1", semantics = "8.18.2")]
#[wire_transient(ar_cancel_flag, doc = "Cancel previous annotations.")]
#[wire_transient(ar_object_label_present_flag, doc = "Label syntax is present.")]
#[wire_transient(
    ar_object_confidence_info_present_flag,
    doc = "A confidence width is present."
)]
#[wire_transient(ar_num_object_updates, doc = "Number of object updates.")]
pub struct VvcAnnotatedRegions {
    /// Pictures are optimized for a purpose other than user viewing.
    pub ar_not_optimized_for_viewing_flag: bool,
    /// Motion information was selected to represent object motion accurately.
    pub ar_true_motion_flag: bool,
    /// An object can be partially or entirely occluded.
    pub ar_occluded_object_flag: bool,
    /// Each new box signals whether the object is only partially visible.
    pub ar_partial_object_flag_present_flag: bool,
    /// Number of confidence bits minus one, if signalled.
    pub ar_object_confidence_length_minus1: Option<u8>,
    /// Present even when the label table has no updates.
    pub labels: Option<VvcRegionLabels>,
    /// Updates in syntax order. An object index can occur more than once.
    pub objects: Box<[VvcRegionObject]>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "region_labels", spec = media_standards::H274_V4, syntax = "8.18.1", semantics = "8.18.2")]
#[wire_transient(
    ar_object_label_language_present_flag,
    doc = "A language tag is present."
)]
#[wire_scope(language_alignment, doc = "One padding bit before the language tag.")]
#[wire_transient(ar_bit_equal_to_zero, doc = "Zero padding before the language tag.")]
#[wire_transient(ar_num_label_updates, doc = "Number of label updates.")]
pub struct VvcRegionLabels {
    /// Unmodified RFC 5646 language tag, absent when unspecified.
    pub ar_object_label_language: Option<Box<str>>,
    /// Assignments and cancellations in syntax order.
    pub updates: Box<[VvcRegionLabel]>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "region_label", spec = media_standards::H274_V4, syntax = "8.18.1", semantics = "8.18.2")]
#[wire_transient(ar_label_cancel_flag, doc = "Cancel the label assignment.")]
#[wire_scope(label_alignment, doc = "One padding bit before the label.")]
#[wire_transient(ar_bit_equal_to_zero, doc = "Zero padding before the label.")]
pub struct VvcRegionLabel {
    /// Label identifier.
    pub ar_label_idx: u8,
    /// None cancels the label. An empty string assigns an empty label.
    pub ar_label: Option<Box<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "region_object", spec = media_standards::H274_V4, syntax = "8.18.1", semantics = "8.18.2")]
#[wire_transient(ar_object_cancel_flag, doc = "Stop tracking this object.")]
pub struct VvcRegionObject {
    /// Object identifier, independent of the label identifier.
    pub ar_object_idx: u8,
    /// None cancels tracking, distinct from an update with no new fields.
    pub update: Option<VvcRegionUpdate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "region_update", spec = media_standards::H274_V4, syntax = "8.18.1", semantics = "8.18.2")]
#[wire_transient(ar_object_label_update_flag, doc = "A new label identifier follows.")]
#[wire_transient(ar_bounding_box_update_flag, doc = "Bounding box information changes.")]
#[wire_transient(ar_bounding_box_cancel_flag, doc = "Cancel the object's previous box.")]
pub struct VvcRegionUpdate {
    /// Absent when no new label identifier is signalled.
    pub ar_object_label_idx: Option<u8>,
    /// The box and any associated confidence or visibility fields change together.
    pub bounding_box: VvcRegionBoxUpdate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcRegionBoxUpdate {
    Inherit,
    Cancel,
    Set(VvcRegionBox),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "region_box", spec = media_standards::H274_V4, syntax = "8.18.1", semantics = "8.18.2")]
pub struct VvcRegionBox {
    /// Vertical offset in SubHeightC units from the cropped picture origin.
    pub ar_bounding_box_top: u16,
    /// Horizontal offset in SubWidthC units from the cropped picture origin.
    pub ar_bounding_box_left: u16,
    /// Width in SubWidthC units, possibly zero.
    pub ar_bounding_box_width: u16,
    /// Height in SubHeightC units, possibly zero.
    pub ar_bounding_box_height: u16,
    /// The object is only partially visible, if signalled.
    pub ar_partial_object_flag: Option<bool>,
    /// Unscaled confidence code, if signalled.
    pub ar_object_confidence: Option<u16>,
}

// All five ue(v) counts and indices in §8.18.2 are bounded by 255.
// Even a maximal update list holds at most 255 labels of 255 bytes each.
fn code(b: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u8> {
    b.try_map_ue(field, |n| {
        u8::try_from(n).map_err(|_| WireCodecError::InvalidData("AR count or index exceeds 255"))
    })
}

impl VvcAnnotatedRegions {
    pub fn summary(&self) -> VvcRegionSummary {
        let mut minimum_size = (0u32, 0u32);
        for object in &self.objects {
            if let Some(VvcRegionBoxUpdate::Set(rect)) = object.update.map(|u| u.bounding_box) {
                let (width, height) = rect.minimum_size();
                minimum_size.0 = minimum_size.0.max(width);
                minimum_size.1 = minimum_size.1.max(height);
            }
        }
        VvcRegionSummary {
            format: VvcRegionFormat {
                occluded: self.ar_occluded_object_flag,
                partial_present: self.ar_partial_object_flag_present_flag,
                confidence_bits: self.ar_object_confidence_length_minus1.map(|n| n + 1),
            },
            minimum_size,
        }
    }

    pub(super) fn decode(b: &mut impl TextCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.ar_cancel_flag)? {
            return Ok(None);
        }
        let mut info = Self {
            ar_not_optimized_for_viewing_flag: b.bit(f.ar_not_optimized_for_viewing_flag)?,
            ar_true_motion_flag: b.bit(f.ar_true_motion_flag)?,
            ar_occluded_object_flag: b.bit(f.ar_occluded_object_flag)?,
            ar_partial_object_flag_present_flag: b.bit(f.ar_partial_object_flag_present_flag)?,
            ar_object_confidence_length_minus1: None,
            labels: None,
            objects: Box::default(),
        };
        let labelled = b.bit(f.ar_object_label_present_flag)?;
        if b.bit(f.ar_object_confidence_info_present_flag)? {
            info.ar_object_confidence_length_minus1 =
                Some(b.u8_bits(f.ar_object_confidence_length_minus1, 4)?);
        }
        if labelled {
            info.labels = Some(b.scope(f.labels, VvcRegionLabels::decode)?);
        }
        let count = usize::from(code(b, f.ar_num_object_updates)?);
        // Every entry has at least an index and a cancellation flag.
        let mut objects = Vec::with_capacity(b.available_bits_up_to(count * 2) / 2);
        for i in 0..count {
            objects.push(b.scope_indexed(f.objects, i as u32, |b| info.object(b))?);
        }
        info.objects = objects.into_boxed_slice();
        Ok(Some(info))
    }

    fn object(&self, b: &mut impl BitCursor) -> WireCodecResult<VvcRegionObject> {
        let f = VvcRegionObject::F;
        let ar_object_idx = code(b, f.ar_object_idx)?;
        let update = if b.bit(f.ar_object_cancel_flag)? {
            None
        } else {
            Some(b.scope(f.update, |b| self.update(b))?)
        };
        Ok(VvcRegionObject {
            ar_object_idx,
            update,
        })
    }

    fn update(&self, b: &mut impl BitCursor) -> WireCodecResult<VvcRegionUpdate> {
        let f = VvcRegionUpdate::F;
        let ar_object_label_idx = (self.labels.is_some()
            && b.bit(f.ar_object_label_update_flag)?)
        .then(|| code(b, f.ar_object_label_idx))
        .transpose()?;
        let bounding_box = if !b.bit(f.ar_bounding_box_update_flag)? {
            VvcRegionBoxUpdate::Inherit
        } else if b.bit(f.ar_bounding_box_cancel_flag)? {
            VvcRegionBoxUpdate::Cancel
        } else {
            VvcRegionBoxUpdate::Set(b.scope(f.bounding_box, |b| self.read_box(b))?)
        };
        Ok(VvcRegionUpdate {
            ar_object_label_idx,
            bounding_box,
        })
    }

    fn read_box(&self, b: &mut impl BitCursor) -> WireCodecResult<VvcRegionBox> {
        let f = VvcRegionBox::F;
        Ok(VvcRegionBox {
            ar_bounding_box_top: b.u16_bits(f.ar_bounding_box_top, 16)?,
            ar_bounding_box_left: b.u16_bits(f.ar_bounding_box_left, 16)?,
            ar_bounding_box_width: b.u16_bits(f.ar_bounding_box_width, 16)?,
            ar_bounding_box_height: b.u16_bits(f.ar_bounding_box_height, 16)?,
            ar_partial_object_flag: self
                .ar_partial_object_flag_present_flag
                .then(|| b.bit(f.ar_partial_object_flag))
                .transpose()?,
            ar_object_confidence: self
                .ar_object_confidence_length_minus1
                .map(|n| b.u16_bits(f.ar_object_confidence, u32::from(n) + 1))
                .transpose()?,
        })
    }

    /// Confidence in a newly signalled box, indexed by update position.
    pub fn object_confidence(&self, i: usize) -> Option<f64> {
        let VvcRegionBoxUpdate::Set(rect) = self.objects.get(i)?.update?.bounding_box else {
            return None;
        };
        Some(
            f64::from(rect.ar_object_confidence?)
                * 2f64.powi(-1 - i32::from(self.ar_object_confidence_length_minus1?)),
        )
    }

    pub(super) fn detail_bytes(&self) -> usize {
        size_of_val(&*self.objects)
            + self.labels.as_ref().map_or(0, |labels| {
                size_of_val(&*labels.updates)
                    + labels
                        .ar_object_label_language
                        .as_deref()
                        .map_or(0, str::len)
                    + labels
                        .updates
                        .iter()
                        .filter_map(|u| u.ar_label.as_deref())
                        .map(str::len)
                        .sum::<usize>()
            })
    }
}

impl VvcRegionBox {
    /// §8.18.2 permits zero width or height but the origin must still
    /// lie inside the cropped grid. Sum in u32, including invalid boxes.
    pub fn minimum_size(self) -> (u32, u32) {
        (
            u32::from(self.ar_bounding_box_left) + u32::from(self.ar_bounding_box_width.max(1)),
            u32::from(self.ar_bounding_box_top) + u32::from(self.ar_bounding_box_height.max(1)),
        )
    }
}

impl VvcRegionLabels {
    fn decode(b: &mut impl TextCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let ar_object_label_language = b
            .bit(f.ar_object_label_language_present_flag)?
            .then(|| {
                Text::RegionLanguage.aligned(
                    b,
                    f.language_alignment,
                    f.ar_bit_equal_to_zero,
                    f.ar_object_label_language,
                )
            })
            .transpose()?;
        let count = usize::from(code(b, f.ar_num_label_updates)?);
        let mut updates = Vec::with_capacity(b.available_bits_up_to(count * 2) / 2);
        for i in 0..count {
            updates.push(b.scope_indexed(f.updates, i as u32, VvcRegionLabel::decode)?);
        }
        Ok(Self {
            ar_object_label_language,
            updates: updates.into_boxed_slice(),
        })
    }
}

impl VvcRegionLabel {
    fn decode(b: &mut impl TextCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let ar_label_idx = code(b, f.ar_label_idx)?;
        let ar_label = if b.bit(f.ar_label_cancel_flag)? {
            None
        } else {
            Some(Text::RegionLabel.aligned(
                b,
                f.label_alignment,
                f.ar_bit_equal_to_zero,
                f.ar_label,
            )?)
        };
        Ok(Self {
            ar_label_idx,
            ar_label,
        })
    }
}
