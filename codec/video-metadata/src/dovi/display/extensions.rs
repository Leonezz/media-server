//! A block length counts only the bytes after its level. The level
//! itself need not be byte-aligned. Each block gets its own bounded
//! cursor so neither known nor unknown levels can read a neighbour.
pub mod cmv29;
pub mod cmv40;

use super::super::sequence::{align, bounded};
use wire_codec::{
    BitCursor, BitInspectWith, DEFAULT_MAX_WIRE_FRAME_LEN, InspectLabel, WireCodecError,
    WireCodecResult, WireSchema,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Version {
    V29,
    V40,
}

impl Version {
    // Maximum aggregate counts in the pinned reference implementation.
    fn limit(self) -> u64 {
        match self {
            Self::V29 => 13,
            Self::V40 => 14,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownLevel(u8);
impl UnknownLevel {
    pub const fn get(self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
enum Level {
    L1,
    L2,
    L3,
    L4,
    L5,
    L6,
    L8,
    L9,
    L10,
    L11,
    L253,
    L254,
    L255,
    Unknown(UnknownLevel),
}

impl From<u8> for Level {
    fn from(value: u8) -> Self {
        match value {
            1 => Self::L1,
            2 => Self::L2,
            3 => Self::L3,
            4 => Self::L4,
            5 => Self::L5,
            6 => Self::L6,
            8 => Self::L8,
            9 => Self::L9,
            10 => Self::L10,
            11 => Self::L11,
            253 => Self::L253,
            254 => Self::L254,
            255 => Self::L255,
            other => Self::Unknown(UnknownLevel(other)),
        }
    }
}

impl Level {
    fn policy(self) -> Option<(Version, usize)> {
        match self {
            Self::L2 => Some((Version::V29, 8)),
            Self::L1 | Self::L4 | Self::L5 | Self::L6 | Self::L255 => Some((Version::V29, 1)),
            Self::L8 => Some((Version::V40, 5)),
            Self::L10 => Some((Version::V40, 4)),
            Self::L3 | Self::L9 | Self::L11 | Self::L253 | Self::L254 => Some((Version::V40, 1)),
            Self::Unknown(_) => None,
        }
    }
    fn accepts(self, bytes: u32) -> bool {
        match self {
            Self::L1 => bytes == cmv29::Level1::BYTES,
            Self::L3 => bytes == cmv40::Level3::BYTES,
            Self::L2 => bytes == cmv29::Level2::BYTES,
            Self::L4 => bytes == cmv29::Level4::BYTES,
            Self::L5 => bytes == cmv29::Level5::BYTES,
            Self::L6 => bytes == cmv29::Level6::BYTES,
            Self::L8 => cmv40::TrimLength::try_from(bytes).is_ok(),
            Self::L9 => matches!(bytes, cmv40::Level9::PRESET | cmv40::Level9::CUSTOM),
            Self::L10 => matches!(bytes, cmv40::Level10::PRESET | cmv40::Level10::CUSTOM),
            Self::L11 => bytes == cmv40::Level11::BYTES,
            Self::L253 => bytes <= cmv40::MAX_FILLER_BYTES,
            Self::L254 => bytes == cmv40::Level254::BYTES,
            Self::L255 => bytes == cmv29::Level255::BYTES,
            Self::Unknown(_) => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::DOVI_EXT_3_5,
    reference(spec = media_standards::DOVI_CM29_3_5, role = syntax),
    reference(spec = media_standards::DOVI_CM40_3_5, role = syntax)
)]
#[wire_transient(num_ext_blocks, doc = "Number of extension blocks in this group.")]
#[wire_transient(
    dm_alignment_zero_bit,
    doc = "Zero alignment bit before the first block."
)]
#[wire_transient(
    ext_block_length,
    unit = "bytes",
    doc = "Encoded payload length excluding the level."
)]
#[wire_transient(
    ext_block_level,
    doc = "The level selects a block layout in this group."
)]
#[wire_transient(
    ext_dm_alignment_zero_bit,
    doc = "Zero fill bit at the end of the block payload."
)]
#[wire_opaque(
    unknown_ext_block_data,
    doc = "Complete unrecognised extension payload, excluding its level."
)]
pub struct Extensions {
    #[wire(doc = "Extension blocks in transmission order.")]
    pub block: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Level1(cmv29::Level1),
    Level2(cmv29::Level2),
    Level3(cmv40::Level3),
    Level4(cmv29::Level4),
    Level5(cmv29::Level5),
    Level6(cmv29::Level6),
    Level8(cmv40::Level8),
    Level9(cmv40::Level9),
    Level10(cmv40::Level10),
    Level11(cmv40::Level11),
    Level253(cmv40::Level253),
    Level254(cmv40::Level254),
    Level255(cmv29::Level255),
    Unknown { level: UnknownLevel, bytes: u32 },
}

struct Header {
    level: Level,
    bytes: u32,
}

impl BitInspectWith<Header> for Block {
    type Error = WireCodecError;
    fn decode_traced_bits_with<C: BitCursor>(
        c: &mut C,
        Header { level, bytes }: Header,
    ) -> WireCodecResult<Self> {
        let f = Extensions::F;
        let block = match level {
            Level::L1 => Self::Level1(cmv29::Level1::read(c)?),
            Level::L2 => Self::Level2(cmv29::Level2::read(c)?),
            Level::L3 => Self::Level3(cmv40::Level3::read(c)?),
            Level::L4 => Self::Level4(cmv29::Level4::read(c)?),
            Level::L5 => Self::Level5(cmv29::Level5::read(c)?),
            Level::L6 => Self::Level6(cmv29::Level6::read(c)?),
            Level::L8 => Self::Level8(cmv40::Level8::read(c, cmv40::TrimLength::try_from(bytes)?)?),
            Level::L9 => Self::Level9(cmv40::Level9::read(c, bytes)?),
            Level::L10 => Self::Level10(cmv40::Level10::read(c, bytes)?),
            Level::L11 => Self::Level11(cmv40::Level11::read(c)?),
            Level::L253 => Self::Level253(cmv40::Level253::read(c, bytes)?),
            Level::L254 => Self::Level254(cmv40::Level254::read(c)?),
            Level::L255 => Self::Level255(cmv29::Level255::read(c)?),
            Level::Unknown(level) => {
                if bytes != 0 {
                    c.bit_range(f.unknown_ext_block_data, bytes * u8::BITS)?;
                }
                Self::Unknown { level, bytes }
            }
        };
        align(c, f.ext_dm_alignment_zero_bit)?;
        Ok(block)
    }
}

pub(super) fn group(c: &mut impl BitCursor, version: Version) -> WireCodecResult<Extensions> {
    let f = Extensions::F;
    let count = c.try_map_ue(f.num_ext_blocks, |v| bounded(v, version.limit()))?;
    align(c, f.dm_alignment_zero_bit)?;
    let mut block = Vec::with_capacity(count as usize);
    let mut counts = [0u8; u8::MAX as usize + 1];
    for index in 0..count {
        block.push(
            c.scope_indexed(f.block, index as u32, |c| -> WireCodecResult<_> {
                let bytes = c.try_map_ue(f.ext_block_length, |v| {
                    bounded(v, DEFAULT_MAX_WIRE_FRAME_LEN as u64).map(|n| n as u32)
                })?;
                let level = c.try_map_bits(f.ext_block_level, u8::BITS, |value| {
                    let level = Level::from(value as u8);
                    if let Some((expected, limit)) = level.policy() {
                        if version != expected {
                            return Err(WireCodecError::InvalidData(
                                "Dolby Vision block in wrong extension group",
                            ));
                        }
                        let n = &mut counts[value as usize];
                        if usize::from(*n) >= limit {
                            return Err(WireCodecError::InvalidData(
                                "too many Dolby Vision blocks of the same level",
                            ));
                        }
                        *n += 1;
                    }
                    Ok(level)
                })?;
                if !level.accepts(bytes) {
                    return Err(c.field_error(
                        f.ext_block_length,
                        WireCodecError::InvalidData("invalid Dolby Vision block length"),
                    ));
                }
                c.msb_section::<Block, _>(bytes * u8::BITS, Header { level, bytes }, |_| {})
            })?,
        );
    }
    Ok(Extensions { block })
}
