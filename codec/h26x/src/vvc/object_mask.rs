//! H.274 §8.33. The association of each mask picture with an SDI layer
//! requires the active CVS. Output-order inheritance is not part of parsing.
use super::MAX_SEI_DETAIL_HEAP_BYTES;
use crate::SeiReader;
use wire_codec::{
    BitCursor, BitRead, FieldSpec, SyntaxValue, WireCodecError, WireCodecResult, WireSchema,
};

// Eq. (110) iterates associations, including repeated primary indices.
// For P primary layers the SDI supplies at most P * (64 - P) entries.
const MAX_MASK_PICTURES: usize = 32 * 32;
const MAX_TEXT_BYTES: usize = 255;

// st(v) is one syntax element, including the terminating zero. D.9 prefixes
// use the same reader and may not stop in the middle of the string.
pub(super) trait MaskCursor: BitCursor {
    fn mask_text(&mut self, field: FieldSpec, language: bool) -> WireCodecResult<Box<str>>;
}

impl MaskCursor for SeiReader<'_> {
    fn mask_text(&mut self, field: FieldSpec, language: bool) -> WireCodecResult<Box<str>> {
        self.byte_field(
            field,
            |b| text(b, language),
            |s, _| (SyntaxValue::Text(s.to_string().into()), None),
        )
    }
}

pub(super) fn text(b: &mut impl BitRead, language: bool) -> WireCodecResult<Box<str>> {
    let mut bytes = [0; MAX_TEXT_BYTES];
    for len in 0..=MAX_TEXT_BYTES {
        let byte = b.read_u8(8)?;
        if byte == 0 {
            let text = std::str::from_utf8(&bytes[..len])
                .map_err(|_| WireCodecError::InvalidData("invalid UTF-8 in OMI text"))?;
            if language && !wire_codec::language::is_well_formed(text) {
                return Err(WireCodecError::InvalidData("invalid OMI language tag"));
            }
            return Ok(text.into());
        }
        *bytes
            .get_mut(len)
            .ok_or(WireCodecError::InvalidData("OMI text exceeds 255 bytes"))? = byte;
    }
    unreachable!()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcObjectMaskLabels {
    Absent,
    UnspecifiedLanguage,
    Language(Box<str>),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "object_mask_info", spec = media_standards::H274_V4, syntax = "8.33.1", semantics = "8.33.2")]
#[wire_transient(omi_cancel_flag, doc = "Cancel previous object mask information.")]
#[wire_transient(
    omi_num_aux_pic_layer_minus1,
    doc = "Number of mask picture entries minus one."
)]
#[wire_transient(
    omi_mask_confidence_info_present_flag,
    doc = "Confidence values are present."
)]
#[wire_transient(omi_mask_depth_info_present_flag, doc = "Depth values are present.")]
#[wire_transient(omi_mask_label_info_present_flag, doc = "Text labels are present.")]
#[wire_transient(
    omi_mask_label_language_present_flag,
    doc = "The labels have a language tag."
)]
#[wire_scope(language_alignment, doc = "One padding bit before the language tag.")]
#[wire_transient(omi_bit_equal_to_zero_a, doc = "Zero padding before the language tag.")]
pub struct VvcObjectMaskInfo {
    /// Apply to subsequent pictures of this layer in output order.
    pub omi_persistence_flag: bool,
    /// Number of mask ID bits minus one.
    pub omi_mask_id_length_minus1: u8,
    /// Number of auxiliary sample bits minus eight.
    pub omi_mask_sample_value_length_minus8: u8,
    /// Nonempty updates signal a sample tolerance.
    pub omi_tolerance_present_flag: bool,
    /// Confidence width minus one, if present.
    pub omi_mask_confidence_length_minus1: Option<u8>,
    /// Object depth width minus one, if present.
    pub omi_mask_depth_length_minus1: Option<u8>,
    /// Label presence and optional language.
    pub omi_mask_label_language: VvcObjectMaskLabels,
    /// In order of Eq. (110). None signals inheritance, distinct from an empty update.
    pub pictures: Box<[Option<VvcObjectMaskPicture>]>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "mask_picture", spec = media_standards::H274_V4, syntax = "8.33.1", semantics = "8.33.2")]
#[wire_transient(
    omi_mask_pic_update_flag,
    doc = "Explicit update for this mask picture."
)]
#[wire_transient(omi_num_masks_in_pic, doc = "Number of object masks in this update.")]
pub struct VvcObjectMaskPicture {
    /// Sample tolerance, inferred to be zero when absent.
    pub omi_aux_sample_tolerance: Option<u32>,
    /// Mask records in increasing sample order.
    pub masks: VvcObjectMasks,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcObjectMasks {
    Explicit(Box<[VvcObjectMask]>),
    /// All fields checked, retaining only bounds when details exceed the SEI budget.
    Omitted(VvcObjectMaskBounds),
}

/// Valid OMI at a logical RBSP location, with or without retained details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcObjectMaskRef<'a> {
    Cancelled,
    Detail(&'a VvcObjectMaskInfo),
    Summary(&'a VvcObjectMaskSummary),
}

/// H.274 §8.33.2 constraints available even when individual records were
/// omitted. Inherited entries have no local bounds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcObjectMaskSummary {
    pub persistence: bool,
    pub id_bits: u8,
    pub sample_bits: u8,
    pub tolerance_present: bool,
    pub confidence_bits: Option<u8>,
    pub depth_bits: Option<u8>,
    pub pictures: std::sync::Arc<[Option<VvcObjectMaskBounds>]>,
}

impl VvcObjectMaskSummary {
    pub(super) fn detail_bytes(&self) -> usize {
        2 * size_of::<usize>() + size_of_val(&*self.pictures)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VvcObjectMaskBounds {
    /// At least one mask asserts a prior occurrence in output order.
    pub has_continuation: bool,
    pub count: u32,
    pub max_sample: u32,
    /// Exclusive extents of explicit boxes in SubWidthC and SubHeightC units.
    pub right: u32,
    pub bottom: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "mask", spec = media_standards::H274_V4, syntax = "8.33.1", semantics = "8.33.2")]
#[wire_transient(
    omi_mask_bounding_box_present_flag,
    doc = "An explicit bounding box follows."
)]
#[wire_scope(label_alignment, doc = "One padding bit before the mask label.")]
#[wire_transient(omi_bit_equal_to_zero_b, doc = "Zero padding before the mask label.")]
pub struct VvcObjectMask {
    /// Local identifier in this mask picture.
    pub omi_mask_id: u16,
    /// This ID represents a new object.
    pub omi_mask_id_new_object_flag: bool,
    /// Central auxiliary sample value.
    pub omi_aux_sample_value: u32,
    /// Explicit rectangle, if signalled.
    pub bounding_box: Option<VvcObjectMaskRect>,
    /// Unscaled confidence code.
    pub omi_mask_confidence: Option<u16>,
    /// Relative depth order.
    pub omi_mask_depth: Option<u16>,
    /// UTF-8 label, which can be empty.
    pub omi_mask_label: Option<Box<str>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "bounding_box", spec = media_standards::H274_V4, syntax = "8.33.1", semantics = "8.33.2")]
pub struct VvcObjectMaskRect {
    /// Vertical offset in SubHeightC units.
    pub omi_mask_top: u16,
    /// Horizontal offset in SubWidthC units.
    pub omi_mask_left: u16,
    /// Width in SubWidthC units minus one.
    pub omi_mask_width_minus1: u16,
    /// Height in SubHeightC units minus one.
    pub omi_mask_height_minus1: u16,
}

fn align(
    b: &mut impl BitCursor,
    scope: wire_codec::ScopeSpec,
    zero: FieldSpec,
) -> WireCodecResult<()> {
    let mut index = 0;
    while !b.is_byte_aligned() {
        b.scope_indexed(scope, index, |b| {
            b.try_map_bit(zero, |v| {
                (!v).then_some(())
                    .ok_or(WireCodecError::InvalidData("nonzero OMI alignment bit"))
            })
        })?;
        index += 1;
    }
    Ok(())
}

impl VvcObjectMaskInfo {
    pub(super) fn summary(&self) -> VvcObjectMaskSummary {
        VvcObjectMaskSummary {
            persistence: self.omi_persistence_flag,
            id_bits: self.omi_mask_id_length_minus1 + 1,
            sample_bits: self.omi_mask_sample_value_length_minus8 + 8,
            tolerance_present: self.omi_tolerance_present_flag,
            confidence_bits: self.omi_mask_confidence_length_minus1.map(|n| n + 1),
            depth_bits: self.omi_mask_depth_length_minus1.map(|n| n + 1),
            pictures: self
                .pictures
                .iter()
                .map(|p| p.as_ref().map(|p| p.masks.bounds()))
                .collect(),
        }
    }

    pub(super) fn decode(b: &mut impl MaskCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.omi_cancel_flag)? {
            return Ok(None);
        }
        let omi_persistence_flag = b.bit(f.omi_persistence_flag)?;
        let count =
            b.try_map_ue(f.omi_num_aux_pic_layer_minus1, |n| {
                (n < MAX_MASK_PICTURES as u64).then_some(n as usize).ok_or(
                    WireCodecError::InvalidData("too many OMI auxiliary pictures"),
                )
            })? + 1;
        let omi_mask_id_length_minus1 = b.try_map_ue(f.omi_mask_id_length_minus1, |n| {
            (n <= 15)
                .then_some(n as u8)
                .ok_or(WireCodecError::InvalidData("invalid OMI mask ID width"))
        })?;
        let omi_mask_sample_value_length_minus8 =
            b.try_map_ue(f.omi_mask_sample_value_length_minus8, |n| {
                (n <= 24)
                    .then_some(n as u8)
                    .ok_or(WireCodecError::InvalidData("invalid OMI sample width"))
            })?;
        let omi_tolerance_present_flag = b.bit(f.omi_tolerance_present_flag)?;
        let omi_mask_confidence_length_minus1 = b
            .bit(f.omi_mask_confidence_info_present_flag)?
            .then(|| b.u8_bits(f.omi_mask_confidence_length_minus1, 4))
            .transpose()?;
        let omi_mask_depth_length_minus1 = b
            .bit(f.omi_mask_depth_info_present_flag)?
            .then(|| b.u8_bits(f.omi_mask_depth_length_minus1, 4))
            .transpose()?;
        let omi_mask_label_language = if !b.bit(f.omi_mask_label_info_present_flag)? {
            VvcObjectMaskLabels::Absent
        } else if b.bit(f.omi_mask_label_language_present_flag)? {
            align(b, f.language_alignment, f.omi_bit_equal_to_zero_a)?;
            VvcObjectMaskLabels::Language(b.mask_text(f.omi_mask_label_language, true)?)
        } else {
            VvcObjectMaskLabels::UnspecifiedLanguage
        };
        let mut info = Self {
            omi_persistence_flag,
            omi_mask_id_length_minus1,
            omi_mask_sample_value_length_minus8,
            omi_tolerance_present_flag,
            omi_mask_confidence_length_minus1,
            omi_mask_depth_length_minus1,
            omi_mask_label_language,
            pictures: Box::default(),
        };
        let mut budget = MAX_SEI_DETAIL_HEAP_BYTES
            - info.detail_bytes()
            - count * size_of::<Option<VvcObjectMaskPicture>>();
        let mut pictures = Vec::with_capacity(b.available_bits_up_to(count));
        for i in 0..count {
            pictures.push(
                b.scope_indexed(f.pictures, i as u32, |b| info.read_picture(b, &mut budget))?,
            );
        }
        info.pictures = pictures.into_boxed_slice();
        Ok(Some(info))
    }

    fn read_picture(
        &self,
        b: &mut impl MaskCursor,
        budget: &mut usize,
    ) -> WireCodecResult<Option<VvcObjectMaskPicture>> {
        let f = VvcObjectMaskPicture::F;
        if !b.bit(f.omi_mask_pic_update_flag)? {
            return Ok(None);
        }
        let id_bits = u32::from(self.omi_mask_id_length_minus1) + 1;
        let sample_bits = u32::from(self.omi_mask_sample_value_length_minus8) + 8;
        let count = b.try_map_ue(f.omi_num_masks_in_pic, |n| {
            (n <= 1u64 << id_bits)
                .then_some(n as u32)
                .ok_or(WireCodecError::InvalidData(
                    "OMI mask count exceeds ID space",
                ))
        })?;
        let omi_aux_sample_tolerance = (count != 0 && self.omi_tolerance_present_flag)
            .then(|| b.u32_bits(f.omi_aux_sample_tolerance, sample_bits))
            .transpose()?;
        let mut state = MaskState {
            ids: if count > 1 {
                vec![0; (1usize << id_bits).div_ceil(64)]
            } else {
                Vec::new()
            },
            previous: None,
            tolerance: omi_aux_sample_tolerance.unwrap_or(0),
        };
        // Never preallocate unbounded strings or trust a signalled count
        // without checking both the detail budget and the available bits.
        let mut bytes = count as usize * size_of::<VvcObjectMask>();
        let min_bits = (id_bits + sample_bits + 2) as usize * count as usize;
        let mut kept =
            (bytes <= *budget && b.has_bits(min_bits)).then(|| Vec::with_capacity(count as usize));
        let mut bounds = VvcObjectMaskBounds::default();
        for j in 0..count {
            let mask = b.scope_indexed(f.masks, j, |b| self.read_mask(b, &mut state))?;
            bounds.include(&mask);
            bytes += mask.label_bytes();
            if bytes > *budget {
                kept = None;
            }
            if let Some(values) = &mut kept {
                values.push(mask);
            }
        }
        let masks = if let Some(values) = kept {
            *budget -= bytes;
            VvcObjectMasks::Explicit(values.into_boxed_slice())
        } else {
            VvcObjectMasks::Omitted(bounds)
        };
        Ok(Some(VvcObjectMaskPicture {
            omi_aux_sample_tolerance,
            masks,
        }))
    }

    fn read_mask(
        &self,
        b: &mut impl MaskCursor,
        state: &mut MaskState,
    ) -> WireCodecResult<VvcObjectMask> {
        let f = VvcObjectMask::F;
        let omi_mask_id = b.try_map_bits(
            f.omi_mask_id,
            u32::from(self.omi_mask_id_length_minus1) + 1,
            |id| {
                if !state.ids.is_empty() {
                    let word = &mut state.ids[id as usize / 64];
                    let bit = 1u64 << (id % 64);
                    if *word & bit != 0 {
                        return Err(WireCodecError::InvalidData("duplicate OMI mask ID"));
                    }
                    *word |= bit;
                }
                Ok(id as u16)
            },
        )?;
        let omi_mask_id_new_object_flag = b.bit(f.omi_mask_id_new_object_flag)?;
        let omi_aux_sample_value = b.try_map_bits(
            f.omi_aux_sample_value,
            u32::from(self.omi_mask_sample_value_length_minus8) + 8,
            |v| {
                // Rearrange both sides in u64, even for a 32-bit tolerance.
                if state
                    .previous
                    .is_some_and(|prev| v <= u64::from(prev) + 2 * u64::from(state.tolerance))
                {
                    return Err(WireCodecError::InvalidData(
                        "overlapping or unordered OMI samples",
                    ));
                }
                Ok(v as u32)
            },
        )?;
        state.previous = Some(omi_aux_sample_value);
        let bounding_box = b
            .bit(f.omi_mask_bounding_box_present_flag)?
            .then(|| b.scope(f.bounding_box, VvcObjectMaskRect::decode))
            .transpose()?;
        let omi_mask_confidence = self
            .omi_mask_confidence_length_minus1
            .map(|n| b.u16_bits(f.omi_mask_confidence, u32::from(n) + 1))
            .transpose()?;
        let omi_mask_depth = self
            .omi_mask_depth_length_minus1
            .map(|n| b.u16_bits(f.omi_mask_depth, u32::from(n) + 1))
            .transpose()?;
        let omi_mask_label = if self.omi_mask_label_language == VvcObjectMaskLabels::Absent {
            None
        } else {
            align(b, f.label_alignment, f.omi_bit_equal_to_zero_b)?;
            Some(b.mask_text(f.omi_mask_label, false)?)
        };
        Ok(VvcObjectMask {
            omi_mask_id,
            omi_mask_id_new_object_flag,
            omi_aux_sample_value,
            bounding_box,
            omi_mask_confidence,
            omi_mask_depth,
            omi_mask_label,
        })
    }

    pub(super) fn detail_bytes(&self) -> usize {
        let language = match &self.omi_mask_label_language {
            VvcObjectMaskLabels::Language(s) => s.len(),
            _ => 0,
        };
        language
            + size_of_val(&*self.pictures)
            + self
                .pictures
                .iter()
                .flatten()
                .map(|pic| match &pic.masks {
                    VvcObjectMasks::Explicit(masks) => {
                        size_of_val(&**masks)
                            + masks.iter().map(VvcObjectMask::label_bytes).sum::<usize>()
                    }
                    VvcObjectMasks::Omitted(_) => 0,
                })
                .sum::<usize>()
    }

    fn mask(&self, i: usize, j: usize) -> Option<&VvcObjectMask> {
        let VvcObjectMasks::Explicit(masks) = &self.pictures.get(i)?.as_ref()?.masks else {
            return None;
        };
        masks.get(j)
    }

    /// Eq. (111), for a retained, explicitly signalled mask.
    pub fn mask_id(&self, i: usize, j: usize) -> Option<u32> {
        let id = self.mask(i, j)?.omi_mask_id;
        u32::try_from(i)
            .ok()?
            .checked_shl(u32::from(self.omi_mask_id_length_minus1) + 1)?
            .checked_add(u32::from(id))
    }

    /// Exact binary confidence of a retained mask, Eq. (113).
    pub fn mask_confidence(&self, i: usize, j: usize) -> Option<f64> {
        let v = self.mask(i, j)?.omi_mask_confidence?;
        Some(f64::from(v) * 2f64.powi(-1 - i32::from(self.omi_mask_confidence_length_minus1?)))
    }
}

struct MaskState {
    ids: Vec<u64>,
    previous: Option<u32>,
    tolerance: u32,
}

impl VvcObjectMaskRect {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            omi_mask_top: b.u16_bits(f.omi_mask_top, 16)?,
            omi_mask_left: b.u16_bits(f.omi_mask_left, 16)?,
            omi_mask_width_minus1: b.u16_bits(f.omi_mask_width_minus1, 16)?,
            omi_mask_height_minus1: b.u16_bits(f.omi_mask_height_minus1, 16)?,
        })
    }
}

impl VvcObjectMask {
    fn label_bytes(&self) -> usize {
        self.omi_mask_label.as_ref().map_or(0, |s| s.len())
    }
}

impl VvcObjectMaskBounds {
    fn include(&mut self, mask: &VvcObjectMask) {
        self.has_continuation |= !mask.omi_mask_id_new_object_flag;
        self.count += 1;
        self.max_sample = self.max_sample.max(mask.omi_aux_sample_value);
        if let Some(rect) = mask.bounding_box {
            self.right = self
                .right
                .max(u32::from(rect.omi_mask_left) + u32::from(rect.omi_mask_width_minus1) + 1);
            self.bottom = self
                .bottom
                .max(u32::from(rect.omi_mask_top) + u32::from(rect.omi_mask_height_minus1) + 1);
        }
    }
}

impl VvcObjectMasks {
    pub fn bounds(&self) -> VvcObjectMaskBounds {
        match self {
            Self::Explicit(items) => {
                let mut bounds = VvcObjectMaskBounds::default();
                for mask in items {
                    bounds.include(mask);
                }
                bounds
            }
            Self::Omitted(bounds) => *bounds,
        }
    }
}
