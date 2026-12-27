//! Dolby Vision display management. Encoded values and reference IDs
//! are retained without inheriting state or applying a display transform.
pub mod extensions;

use super::sequence::{bounded, remaining};
use extensions::Extensions;
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

const MAX_DM_ID: u64 = 15;
const MIN_SIGNAL_DEPTH: u64 = 8;
const MAX_SIGNAL_DEPTH: u64 = 16;
// The reference reader requires 56 remaining bits, including 40 trailer
// bits. This cursor already excludes the CRC and the terminator.
const SECOND_GROUP_MIN_BITS: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum Compression {
    Full,
    DynamicOnly,
    Unknown(UnknownCompression),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownCompression(u8);

impl UnknownCompression {
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u64> for Compression {
    type Error = WireCodecError;
    fn try_from(raw: u64) -> WireCodecResult<Self> {
        Ok(match bounded(raw, 7)? {
            0 => Self::Full,
            1 => Self::DynamicOnly,
            value => Self::Unknown(UnknownCompression(value as u8)),
        })
    }
}

impl From<Compression> for u8 {
    fn from(value: Compression) -> Self {
        match value {
            Compression::Full => 0,
            Compression::DynamicOnly => 1,
            Compression::Unknown(code) => code.get(),
        }
    }
}

/// A display identifier is a separate namespace from a mapping ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MetadataId(u8);

impl MetadataId {
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u64> for MetadataId {
    type Error = WireCodecError;
    fn try_from(value: u64) -> WireCodecResult<Self> {
        Ok(Self(bounded(value, MAX_DM_ID)? as u8))
    }
}

impl InspectLabel for MetadataId {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Display {
    /// The RPU tail is undelimited after an unsupported mapping.
    BlockedByMapping,
    MissingSequence {
        remaining_bits: u32,
    },
    UnknownCompression {
        remaining_bits: u32,
    },
    Parsed(Box<Metadata>),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_DM_3_5)]
pub struct Metadata {
    #[wire(doc = "Display metadata identifier updated by this payload.")]
    pub affected_dm_metadata_id: MetadataId,
    #[wire(doc = "Display metadata identifier requested for the current picture.")]
    pub current_dm_metadata_id: MetadataId,
    #[wire(doc = "Scene refresh code, retained as the unsigned Exp-Golomb value.")]
    pub scene_refresh_flag: u64,
    #[wire(doc = "Uncompressed signal description. Dynamic-only updates require prior state.")]
    pub signal: Option<Signal>,
    #[wire(doc = "First extension group, CM v2.9.")]
    pub cmv29_metadata: Extensions,
    #[wire(doc = "Second extension group, CM v4.0, when present.")]
    pub cmv40_metadata: Option<Extensions>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_DM_3_5)]
pub struct Signal {
    #[wire(doc = "Row-major signed YCC to RGB matrix coefficients.")]
    pub ycc_to_rgb_coef: [MatrixTerm; 9],
    #[wire(doc = "Unsigned offsets of the three YCC input signals.")]
    pub ycc_to_rgb_offset: [Offset; 3],
    #[wire(doc = "Row-major signed RGB to LMS matrix coefficients.")]
    pub rgb_to_lms_coef: [MatrixTerm; 9],
    #[wire(doc = "Signal electro-optical transfer function code.")]
    pub signal_eotf: u16,
    #[wire(doc = "First EOTF parameter.")]
    pub signal_eotf_param0: u16,
    #[wire(doc = "Second EOTF parameter.")]
    pub signal_eotf_param1: u16,
    #[wire(doc = "Third EOTF parameter.")]
    pub signal_eotf_param2: u32,
    #[wire(unit = "bits", doc = "Source signal depth in the range 8 to 16.")]
    pub signal_bit_depth: u8,
    #[wire(doc = "Source signal colour space code.")]
    pub signal_color_space: u8,
    #[wire(doc = "Source signal chroma sampling code.")]
    pub signal_chroma_format: u8,
    #[wire(doc = "Source range indicator. All two bits are retained.")]
    pub signal_full_range_flag: u8,
    #[wire(doc = "Minimum source luminance as a 12-bit PQ code.")]
    pub source_min_pq: u16,
    #[wire(doc = "Maximum source luminance as a 12-bit PQ code.")]
    pub source_max_pq: u16,
    #[wire(doc = "Diagonal of the source display.")]
    pub source_diagonal: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_DM_3_5)]
pub struct MatrixTerm {
    #[wire(doc = "Signed coefficient in its original fixed-point scale.")]
    pub value: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_DM_3_5)]
pub struct Offset {
    #[wire(doc = "Full unsigned offset word before scaling.")]
    pub value: u32,
}

fn matrix(c: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<[MatrixTerm; 9]> {
    super::indexed(|i| {
        c.scope_indexed(field, i, |c| -> WireCodecResult<_> {
            Ok(MatrixTerm {
                value: c.signed_bits(MatrixTerm::F.value, i16::BITS)? as i16,
            })
        })
    })
}

fn signal(c: &mut impl BitCursor) -> WireCodecResult<Signal> {
    let f = Signal::F;
    let ycc_to_rgb_coef = matrix(c, f.ycc_to_rgb_coef)?;
    let ycc_to_rgb_offset = super::indexed(|i| {
        c.scope_indexed(f.ycc_to_rgb_offset, i, |c| -> WireCodecResult<_> {
            Ok(Offset {
                value: c.u32_bits(Offset::F.value, u32::BITS)?,
            })
        })
    })?;
    let rgb_to_lms_coef = matrix(c, f.rgb_to_lms_coef)?;
    let signal_eotf = c.u16_bits(f.signal_eotf, u16::BITS)?;
    let signal_eotf_param0 = c.u16_bits(f.signal_eotf_param0, u16::BITS)?;
    let signal_eotf_param1 = c.u16_bits(f.signal_eotf_param1, u16::BITS)?;
    let signal_eotf_param2 = c.u32_bits(f.signal_eotf_param2, u32::BITS)?;
    if signal_eotf_param0 == 0
        && signal_eotf_param1 == 0
        && signal_eotf_param2 == 0
        && signal_eotf != u16::MAX
    {
        return Err(c.field_error(
            f.signal_eotf,
            WireCodecError::InvalidData("invalid default Dolby Vision EOTF"),
        ));
    }
    Ok(Signal {
        ycc_to_rgb_coef,
        ycc_to_rgb_offset,
        rgb_to_lms_coef,
        signal_eotf,
        signal_eotf_param0,
        signal_eotf_param1,
        signal_eotf_param2,
        signal_bit_depth: c.try_map_bits(f.signal_bit_depth, 5, |value| {
            if !(MIN_SIGNAL_DEPTH..=MAX_SIGNAL_DEPTH).contains(&value) {
                return Err(WireCodecError::ValueOutOfRange {
                    value,
                    min: MIN_SIGNAL_DEPTH,
                    max: MAX_SIGNAL_DEPTH,
                });
            }
            Ok(value as u8)
        })?,
        signal_color_space: c.u8_bits(f.signal_color_space, 2)?,
        signal_chroma_format: c.u8_bits(f.signal_chroma_format, 2)?,
        signal_full_range_flag: c.u8_bits(f.signal_full_range_flag, 2)?,
        source_min_pq: c.u16_bits(f.source_min_pq, 12)?,
        source_max_pq: c.u16_bits(f.source_max_pq, 12)?,
        source_diagonal: c.u16_bits(f.source_diagonal, 10)?,
    })
}

pub(super) fn parse(c: &mut impl BitCursor, mode: Compression) -> WireCodecResult<Box<Metadata>> {
    use extensions::Version;
    let f = Metadata::F;
    let affected_dm_metadata_id = c.try_map_ue(f.affected_dm_metadata_id, MetadataId::try_from)?;
    let current_dm_metadata_id = c.try_map_ue(f.current_dm_metadata_id, MetadataId::try_from)?;
    let scene_refresh_flag = c.ue(f.scene_refresh_flag)?;
    let signal = match mode {
        Compression::Full => Some(c.scope(f.signal, signal)?),
        Compression::DynamicOnly => None,
        Compression::Unknown(_) => {
            return Err(WireCodecError::InvalidData(
                "unknown display metadata compression",
            ));
        }
    };
    let cmv29_metadata = c.scope(f.cmv29_metadata, |c| extensions::group(c, Version::V29))?;
    let cmv40_metadata = (remaining(c)? >= SECOND_GROUP_MIN_BITS)
        .then(|| c.scope(f.cmv40_metadata, |c| extensions::group(c, Version::V40)))
        .transpose()?;
    Ok(Box::new(Metadata {
        affected_dm_metadata_id,
        current_dm_metadata_id,
        scene_refresh_flag,
        signal,
        cmv29_metadata,
        cmv40_metadata,
    }))
}
