//! CM v4.0 extension block payloads. Variant sizes select a defined
//! prefix of the trim and primary fields. No omitted values are defaulted.
use super::cmv29::Trim;
use crate::dovi::{fixed, indexed};
use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL3_3_5)]
pub struct Level3 {
    #[wire(doc = "Minimum PQ code offset.")]
    pub min_pq_offset: u16,
    #[wire(doc = "Maximum PQ code offset.")]
    pub max_pq_offset: u16,
    #[wire(doc = "Average PQ code offset.")]
    pub avg_pq_offset: u16,
}

impl Level3 {
    pub(super) const BYTES: u32 = 5;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            min_pq_offset: c.u16_bits(f.min_pq_offset, 12)?,
            max_pq_offset: c.u16_bits(f.max_pq_offset, 12)?,
            avg_pq_offset: c.u16_bits(f.avg_pq_offset, 12)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TrimLength {
    Base,
    Contrast,
    Clip,
    Saturation,
    Hue,
}

impl TryFrom<u32> for TrimLength {
    type Error = WireCodecError;
    fn try_from(bytes: u32) -> WireCodecResult<Self> {
        match bytes {
            10 => Ok(Self::Base),
            12 => Ok(Self::Contrast),
            13 => Ok(Self::Clip),
            19 => Ok(Self::Saturation),
            25 => Ok(Self::Hue),
            _ => Err(WireCodecError::InvalidData("invalid level 8 trim length")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL8_3_5)]
pub struct Level8 {
    #[wire(doc = "Trim target display index.")]
    pub target_display_index: u8,
    #[wire(doc = "Creative adjustment shared with level 2.")]
    pub trim: Trim,
    #[wire(doc = "Unsigned 12-bit weight for the trim target.")]
    pub ms_weight: u16,
    /// Longer forms add consecutive fields to the same block.
    #[wire(skip)]
    pub target_mid_contrast: Option<Contrast>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL8_3_5)]
pub struct Contrast {
    #[wire(
        rename = "target_mid_contrast",
        doc = "Mid-tone contrast of the trim target."
    )]
    pub value: u16,
    /// The clipping suffix requires a preceding mid-tone contrast.
    #[wire(skip)]
    pub clip_trim: Option<Clip>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL8_3_5)]
pub struct Clip {
    #[wire(rename = "clip_trim", doc = "Trim for clipped highlights.")]
    pub value: u16,
    /// Saturation adjustments with an optional hue vector.
    #[wire(skip)]
    pub vectors: Option<Vectors>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL8_3_5)]
pub struct Vectors {
    #[wire(doc = "Six saturation values in encoded order.")]
    pub saturation_vector_field: [VectorEntry; 6],
    #[wire(doc = "Optional six hue values in encoded order.")]
    pub hue_vector_field: Option<[VectorEntry; 6]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL8_3_5)]
pub struct VectorEntry {
    #[wire(doc = "Raw vector adjustment byte.")]
    pub value: u8,
}

fn vectors(c: &mut impl BitCursor, hue: bool) -> WireCodecResult<Vectors> {
    let f = Vectors::F;
    let mut vector = |field: FieldSpec| {
        indexed(|i| {
            c.scope_indexed(field, i, |c| -> WireCodecResult<_> {
                Ok(VectorEntry {
                    value: c.u8_bits(VectorEntry::F.value, u8::BITS)?,
                })
            })
        })
    };
    Ok(Vectors {
        saturation_vector_field: vector(f.saturation_vector_field)?,
        hue_vector_field: hue.then(|| vector(f.hue_vector_field)).transpose()?,
    })
}

impl Clip {
    fn read(c: &mut impl BitCursor, len: TrimLength) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            value: c.u16_bits(f.value, 12)?,
            vectors: (len != TrimLength::Clip)
                .then(|| vectors(c, len == TrimLength::Hue))
                .transpose()?,
        })
    }
}

impl Contrast {
    fn read(c: &mut impl BitCursor, len: TrimLength) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            value: c.u16_bits(f.value, 12)?,
            clip_trim: (len != TrimLength::Contrast)
                .then(|| Clip::read(c, len))
                .transpose()?,
        })
    }
}

impl Level8 {
    pub(super) fn read(c: &mut impl BitCursor, len: TrimLength) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            target_display_index: c.u8_bits(f.target_display_index, u8::BITS)?,
            trim: c.scope(f.trim, Trim::read)?,
            ms_weight: c.u16_bits(f.ms_weight, 12)?,
            target_mid_contrast: (len != TrimLength::Base)
                .then(|| Contrast::read(c, len))
                .transpose()?,
        })
    }
}

// Index 255 carries eight explicit coordinates. All other indices
// refer to preset primaries and have no following coordinate words.
const CUSTOM_INDEX: u8 = u8::MAX;
const PRESET_DISPLAYS: [u8; 11] = [1, 16, 18, 21, 27, 28, 37, 38, 42, 48, 49];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresetIndex(u8);
impl PresetIndex {
    pub const fn get(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Primaries {
    Preset(PresetIndex),
    Custom(Coordinates),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL9_3_5,reference(spec = media_standards::DOVI_LEVEL10_3_5,role = syntax))]
pub struct Coordinates {
    #[wire(doc = "Encoded red x chromaticity coordinate.")]
    pub red_x: u16,
    #[wire(doc = "Encoded red y chromaticity coordinate.")]
    pub red_y: u16,
    #[wire(doc = "Encoded green x chromaticity coordinate.")]
    pub green_x: u16,
    #[wire(doc = "Encoded green y chromaticity coordinate.")]
    pub green_y: u16,
    #[wire(doc = "Encoded blue x chromaticity coordinate.")]
    pub blue_x: u16,
    #[wire(doc = "Encoded blue y chromaticity coordinate.")]
    pub blue_y: u16,
    #[wire(doc = "Encoded white x chromaticity coordinate.")]
    pub white_x: u16,
    #[wire(doc = "Encoded white y chromaticity coordinate.")]
    pub white_y: u16,
}

fn primaries(c: &mut impl BitCursor, field: FieldSpec, custom: bool) -> WireCodecResult<Primaries> {
    let index = c.try_map_bits(field, u8::BITS, |v| {
        let code = v as u8;
        if (code == CUSTOM_INDEX) != custom {
            return Err(WireCodecError::InvalidData(
                "primary index and block length disagree",
            ));
        }
        Ok(code)
    })?;
    if !custom {
        return Ok(Primaries::Preset(PresetIndex(index)));
    }
    let f = Coordinates::F;
    let mut term = |field| {
        c.try_map_bits(field, u16::BITS, |v| {
            if v == 0 {
                return Err(WireCodecError::InvalidData(
                    "zero custom primary coordinate",
                ));
            }
            Ok(v as u16)
        })
    };
    Ok(Primaries::Custom(Coordinates {
        red_x: term(f.red_x)?,
        red_y: term(f.red_y)?,
        green_x: term(f.green_x)?,
        green_y: term(f.green_y)?,
        blue_x: term(f.blue_x)?,
        blue_y: term(f.blue_y)?,
        white_x: term(f.white_x)?,
        white_y: term(f.white_y)?,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL9_3_5)]
pub struct Level9 {
    #[wire(
        rename = "source_primary_index",
        doc = "Source primary index, 255 for custom coordinates."
    )]
    pub source: Primaries,
}

impl Level9 {
    pub(super) const PRESET: u32 = 1;
    pub(super) const CUSTOM: u32 = 17;
    pub(super) fn read(c: &mut impl BitCursor, bytes: u32) -> WireCodecResult<Self> {
        Ok(Self {
            source: primaries(c, Self::F.source, bytes == Self::CUSTOM)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL10_3_5)]
pub struct Level10 {
    #[wire(doc = "Custom target display index.")]
    pub target_display_index: u8,
    #[wire(doc = "Target maximum PQ code.")]
    pub target_max_pq: u16,
    #[wire(doc = "Target minimum PQ code.")]
    pub target_min_pq: u16,
    #[wire(
        rename = "target_primary_index",
        doc = "Target primary index, 255 for custom coordinates."
    )]
    pub target: Primaries,
}

impl Level10 {
    pub(super) const PRESET: u32 = 5;
    pub(super) const CUSTOM: u32 = 21;
    pub(super) fn read(c: &mut impl BitCursor, bytes: u32) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            target_display_index: c.try_map_bits(f.target_display_index, u8::BITS, |v| {
                let index = v as u8;
                if PRESET_DISPLAYS.contains(&index) {
                    return Err(WireCodecError::InvalidData(
                        "preset index for a custom display",
                    ));
                }
                Ok(index)
            })?,
            target_max_pq: c.u16_bits(f.target_max_pq, 12)?,
            target_min_pq: c.u16_bits(f.target_min_pq, 12)?,
            target: primaries(c, f.target, bytes == Self::CUSTOM)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL11_3_5)]
#[wire_transient(reserved_byte3, doc = "Final reserved byte, required to be zero.")]
pub struct Level11 {
    #[wire(doc = "Content type code.")]
    pub content_type: u8,
    #[wire(doc = "Unassigned high bits of the second byte.")]
    pub reserved_bits: u8,
    #[wire(doc = "Reference mode is active for this content.")]
    pub reference_mode_flag: bool,
    #[wire(doc = "White point code.")]
    pub whitepoint: u8,
    #[wire(doc = "Third byte, retained for inspection.")]
    pub reserved_byte2: u8,
}
impl Level11 {
    pub(super) const BYTES: u32 = 4;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let value = Self {
            content_type: c.try_map_bits(f.content_type, u8::BITS, |v| {
                super::bounded(v, 15).map(|n| n as u8)
            })?,
            reserved_bits: c.u8_bits(f.reserved_bits, 3)?,
            reference_mode_flag: c.bit(f.reference_mode_flag)?,
            whitepoint: c.u8_bits(f.whitepoint, 4)?,
            reserved_byte2: c.u8_bits(f.reserved_byte2, u8::BITS)?,
        };
        fixed(c, f.reserved_byte3, u8::BITS, 0)?;
        Ok(value)
    }
}

pub(super) const MAX_FILLER_BYTES: u32 = 66;
const FILLER_BYTE: u8 = 0x55;

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL253_3_5)]
pub struct Level253 {
    #[wire(doc = "Sequence of constant filler bytes.")]
    pub filler: Vec<Filler>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL253_3_5)]
pub struct Filler {
    #[wire(hex, doc = "Filler byte fixed at 0x55.")]
    pub value: u8,
}

impl Level253 {
    pub(super) fn read(c: &mut impl BitCursor, bytes: u32) -> WireCodecResult<Self> {
        let mut filler = Vec::with_capacity(bytes as usize);
        for i in 0..bytes {
            filler.push(
                c.scope_indexed(Self::F.filler, i, |c| -> WireCodecResult<_> {
                    fixed(c, Filler::F.value, u8::BITS, FILLER_BYTE.into())?;
                    Ok(Filler { value: FILLER_BYTE })
                })?,
            );
        }
        Ok(Self { filler })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL254_3_5)]
pub struct Level254 {
    #[wire(doc = "Display management mode.")]
    pub dm_mode: u8,
    #[wire(doc = "Display management version index.")]
    pub dm_version_index: u8,
}

impl Level254 {
    pub(super) const BYTES: u32 = 2;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            dm_mode: c.u8_bits(f.dm_mode, 8)?,
            dm_version_index: c.u8_bits(f.dm_version_index, 8)?,
        })
    }
}
