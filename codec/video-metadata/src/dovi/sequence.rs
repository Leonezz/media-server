//! VDR processing information from dolby_vision 3.5.0. Code points here
//! describe the transformation, independently of the transport's profile.
use super::display::{self, Compression, Display};
use super::mapping::{self, Mapping, Reference};
use wire_codec::{
    BitCursor, BitInspectWith, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema,
};

const FORMAT_18: u16 = 18;
const MAX_PROFILE: u8 = 1;
const LEVEL: u8 = 0;
const MAX_DENOM: u64 = 23;
const MAX_VDR_DEPTH_MINUS8: u64 = 6;
const MAX_MAPPING_ID: u64 = 15;
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[repr(u8)]
enum Representation {
    Fixed = 0,
    Floating = 1,
}

impl TryFrom<u64> for Representation {
    type Error = WireCodecError;

    fn try_from(raw: u64) -> WireCodecResult<Self> {
        Ok(
            if bounded(raw, Self::Floating as u64)? == Self::Fixed as u64 {
                Self::Fixed
            } else {
                Self::Floating
            },
        )
    }
}

/// A reference in the VDR mapping namespace, distinct from DM metadata IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MappingId(u8);

impl MappingId {
    pub const fn get(self) -> u8 {
        self.0
    }

    pub(super) fn read(c: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<Self> {
        c.try_map_ue(field, Self::try_from)
    }
}

impl TryFrom<u64> for MappingId {
    type Error = WireCodecError;
    fn try_from(value: u64) -> WireCodecResult<Self> {
        Ok(Self(bounded(value, MAX_MAPPING_ID)? as u8))
    }
}

impl InspectLabel for MappingId {}

/// A single Exp-Golomb value packs the EL depth increment into its low
/// octet. Preserve the extension octet, including its reserved high bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnhancementDepth(u16);

impl EnhancementDepth {
    pub const fn minus8(self) -> u8 {
        self.0.to_le_bytes()[0]
    }
    pub const fn extension(self) -> u8 {
        self.0.to_le_bytes()[1]
    }
}

impl TryFrom<u64> for EnhancementDepth {
    type Error = WireCodecError;
    fn try_from(value: u64) -> WireCodecResult<Self> {
        let word = Self(bounded(value, u16::MAX.into())? as u16);
        bounded(word.minus8().into(), MAX_DEPTH_MINUS8)?;
        Ok(word)
    }
}

impl InspectLabel for EnhancementDepth {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_RPU_HEADER_3_5)]
pub struct FixedPoint {
    #[wire(
        unit = "bits",
        doc = "Fractional bits in each fixed-point mapping coefficient."
    )]
    pub coefficient_log2_denom: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coefficients {
    Fixed(FixedPoint),
    Floating,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_RPU_HEADER_3_5)]
pub struct Sequence {
    #[wire(doc = "Whether chroma resampling uses an explicit filter.")]
    pub chroma_resampling_explicit_filter_flag: bool,
    #[wire(
        rename = "coefficient_data_type",
        doc = "Fixed-point (0) or 32-bit floating point (1) mapping coefficients."
    )]
    pub coefficients: Coefficients,
    #[wire(doc = "Normalization indicator of the reference processing unit.")]
    pub vdr_rpu_normalized_idc: u8,
    #[wire(doc = "Full-range base layer video values.")]
    pub bl_video_full_range_flag: bool,
    #[wire(doc = "Base layer bit depth minus eight.")]
    pub bl_bit_depth_minus8: u8,
    #[wire(doc = "Packed enhancement layer bit depth increment and extended mapping indicator.")]
    pub el_bit_depth_minus8: EnhancementDepth,
    #[wire(doc = "Processing bit depth minus eight.")]
    pub vdr_bit_depth_minus8: u8,
    #[wire(doc = "Base layer spatial resampling filter flag.")]
    pub spatial_resampling_filter_flag: bool,
    #[wire(doc = "Display metadata compression method. Code 1 omits the static signal fields.")]
    pub dm_compression: Compression,
    #[wire(doc = "Enhancement layer spatial resampling filter flag.")]
    pub el_spatial_resampling_filter_flag: bool,
    #[wire(doc = "When set, no enhancement residual parameters follow the pivots.")]
    pub disable_residual_flag: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_RPU_HEADER_3_5)]
#[wire_transient(
    use_prev_vdr_rpu_flag,
    doc = "Selects the previous mapping ID instead of an inline mapping."
)]
#[wire_opaque(
    unsupported_linear_interpolation,
    doc = "Linear interpolation parameters and all dependent data up to the CRC."
)]
#[wire_opaque(
    missing_sequence_data,
    doc = "Mapping parameters that require a sequence from an earlier RPU."
)]
#[wire_transient(
    vdr_dm_metadata_present_flag,
    reference(spec = media_standards::FFMPEG_DOVI_RPU_8, role = semantics),
    doc = "Display metadata follows the mapping. Dynamic-only updates require this flag."
)]
#[wire_opaque(
    missing_display_sequence,
    doc = "Display metadata requiring prior sequence information."
)]
#[wire_opaque(
    unsupported_display_compression,
    doc = "Display metadata with an unknown compression method."
)]
#[wire_opaque(additional_data, doc = "Additional whole bytes preceding the CRC.")]
#[wire_transient(
    alignment_zero_bit,
    doc = "Zero bit aligning the logical RPU to a byte boundary."
)]
pub struct Processing {
    #[wire(
        doc = "Optional sequence information. Absence does not imply default coefficient widths."
    )]
    pub sequence: Option<Sequence>,
    #[wire(
        rename = "vdr_dm_data",
        spec = media_standards::DOVI_DM_3_5,
        doc = "Display management data, including unresolved dependencies."
    )]
    pub display: Option<Display>,
    #[wire(
        rename = "rpu_data_mapping",
        spec = media_standards::DOVI_MAPPING_3_5,
        doc = "Inline mapping parameters, a prior mapping ID or an unresolved sequence dependency."
    )]
    pub mapping: Mapping,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VdrData {
    Format18(Processing),
    Unsupported {
        sequence_present: bool,
        remaining_bits: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_RPU_HEADER_3_5)]
#[wire_transient(
    vdr_seq_info_present_flag,
    doc = "Signals the sequence information branch."
)]
#[wire_opaque(
    unsupported_vdr_data,
    doc = "Unrecognized format, processing profile or level."
)]
pub struct VdrHeader {
    #[wire(hex, doc = "Eleven-bit format code selecting the RPU syntax.")]
    pub rpu_format: u16,
    #[wire(doc = "VDR processing profile, independent of the stream profile.")]
    pub vdr_rpu_profile: u8,
    #[wire(doc = "VDR processing level.")]
    pub vdr_rpu_level: u8,
    #[wire(doc = "Processing data for the signalled syntax.")]
    pub data: VdrData,
}

pub(super) fn bounded(value: u64, max: u64) -> WireCodecResult<u64> {
    if value > max {
        return Err(WireCodecError::ValueOutOfRange { value, min: 0, max });
    }
    Ok(value)
}

fn increment(c: &mut impl BitCursor, field: FieldSpec, max: u64) -> WireCodecResult<u8> {
    c.try_map_ue(field, |value| Ok(bounded(value, max)? as u8))
}

const MAX_DEPTH_MINUS8: u64 = 8;

fn sequence(c: &mut impl BitCursor) -> WireCodecResult<Sequence> {
    let f = Sequence::F;
    let chroma_resampling_explicit_filter_flag = c.bit(f.chroma_resampling_explicit_filter_flag)?;
    let coefficients = match c.try_map_bits(f.coefficients, 2, Representation::try_from)? {
        Representation::Fixed => Coefficients::Fixed(FixedPoint {
            coefficient_log2_denom: increment(c, FixedPoint::F.coefficient_log2_denom, MAX_DENOM)?,
        }),
        Representation::Floating => Coefficients::Floating,
    };
    Ok(Sequence {
        chroma_resampling_explicit_filter_flag,
        coefficients,
        vdr_rpu_normalized_idc: c.u8_bits(f.vdr_rpu_normalized_idc, 2)?,
        bl_video_full_range_flag: c.bit(f.bl_video_full_range_flag)?,
        bl_bit_depth_minus8: increment(c, f.bl_bit_depth_minus8, MAX_DEPTH_MINUS8)?,
        el_bit_depth_minus8: c.try_map_ue(f.el_bit_depth_minus8, EnhancementDepth::try_from)?,
        vdr_bit_depth_minus8: increment(c, f.vdr_bit_depth_minus8, MAX_VDR_DEPTH_MINUS8)?,
        spatial_resampling_filter_flag: c.bit(f.spatial_resampling_filter_flag)?,
        dm_compression: c.try_map_bits(f.dm_compression, 3, Compression::try_from)?,
        el_spatial_resampling_filter_flag: c.bit(f.el_spatial_resampling_filter_flag)?,
        disable_residual_flag: c.bit(f.disable_residual_flag)?,
    })
}

// Use the declared end, not the available prefix. For a short EMDF
// input, the final field must own the failed read and its diagnostic.
pub(super) fn remaining(c: &impl BitCursor) -> WireCodecResult<u32> {
    c.section_remaining_bits()
        .ok_or(WireCodecError::InvalidData("unbounded Dolby Vision syntax"))
}

pub(super) fn remainder(c: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u32> {
    let bits = remaining(c)?;
    if bits != 0 {
        c.bit_range(field, bits)?;
    }
    Ok(bits)
}

// The section starts six bits into the RPU, but ends on an RPU octet.
// Use the declared end for alignment, independent of the EMDF carrier.
pub(super) fn align(c: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<()> {
    for _ in 0..remaining(c)? % u8::BITS {
        c.try_map_bit(field, |bit| {
            if bit {
                return Err(WireCodecError::InvalidData(
                    "nonzero Dolby Vision alignment bit",
                ));
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub(super) struct Body;

impl VdrHeader {
    /// Whether the signalled header selects the processing syntax that
    /// can reference sequence information, mappings and display updates.
    pub const fn supports_processing(format: u16, profile: u8, level: u8) -> bool {
        format == FORMAT_18 && profile <= MAX_PROFILE && level == LEVEL
    }
}

impl BitInspectWith<Body> for VdrHeader {
    type Error = WireCodecError;
    fn decode_traced_bits_with<C: BitCursor>(c: &mut C, _: Body) -> WireCodecResult<Self> {
        let f = Self::F;
        let rpu_format = c.u16_bits(f.rpu_format, 11)?;
        let vdr_rpu_profile = c.u8_bits(f.vdr_rpu_profile, 4)?;
        let vdr_rpu_level = c.u8_bits(f.vdr_rpu_level, 4)?;
        let sequence_present = c.bit(f.vdr_seq_info_present_flag)?;
        let data = if Self::supports_processing(rpu_format, vdr_rpu_profile, vdr_rpu_level) {
            let fields = Processing::F;
            let sequence = sequence_present
                .then(|| c.scope(fields.sequence, sequence))
                .transpose()?;
            let vdr_dm_metadata_present_flag = c.bit(fields.vdr_dm_metadata_present_flag)?;
            // Match FFmpeg n8.0's presence check for compressed updates.
            // dovi_tool 3.5.0 also reads the flag but allows an absent update.
            if sequence.is_some_and(|s| s.dm_compression == Compression::DynamicOnly)
                && !vdr_dm_metadata_present_flag
            {
                return Err(c.field_error(
                    fields.vdr_dm_metadata_present_flag,
                    WireCodecError::InvalidData("compressed display update is missing"),
                ));
            }
            let mapping = if c.bit(fields.use_prev_vdr_rpu_flag)? {
                Mapping::Previous(Reference {
                    prev_vdr_rpu_id: MappingId::read(c, Reference::F.prev_vdr_rpu_id)?,
                })
            } else if let Some(sequence) = &sequence {
                let inline = c.scope(fields.mapping, |c| mapping::inline(c, sequence))?;
                if let mapping::Pieces::Interpolation { remaining_bits, .. } = &inline.pieces
                    && *remaining_bits != 0
                {
                    c.bit_range(fields.unsupported_linear_interpolation, *remaining_bits)?;
                }
                Mapping::Inline(inline)
            } else {
                Mapping::MissingSequence {
                    remaining_bits: remainder(c, fields.missing_sequence_data)?,
                }
            };
            let display = if !vdr_dm_metadata_present_flag {
                None
            } else if !mapping.is_complete() {
                Some(Display::BlockedByMapping)
            } else {
                Some(match sequence.as_ref().map(|s| s.dm_compression) {
                    None => Display::MissingSequence {
                        remaining_bits: remainder(c, fields.missing_display_sequence)?,
                    },
                    Some(Compression::Unknown(_)) => Display::UnknownCompression {
                        remaining_bits: remainder(c, fields.unsupported_display_compression)?,
                    },
                    Some(mode) => {
                        Display::Parsed(c.scope(fields.display, |c| display::parse(c, mode))?)
                    }
                })
            };
            if mapping.is_complete() && matches!(display, None | Some(Display::Parsed(_))) {
                align(c, fields.alignment_zero_bit)?;
                remainder(c, fields.additional_data)?;
            }
            VdrData::Format18(Processing {
                sequence,
                display,
                mapping,
            })
        } else {
            VdrData::Unsupported {
                sequence_present,
                remaining_bits: remainder(c, f.unsupported_vdr_data)?,
            }
        };
        Ok(Self {
            rpu_format,
            vdr_rpu_profile,
            vdr_rpu_level,
            data,
        })
    }
}
