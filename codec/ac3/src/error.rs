use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

/// Well-formed Enhanced AC-3 features that require additional synthesis
/// processing. Indexing and BSI inspection remain available.
#[cfg(feature = "decode")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eac3Feature {
    DependentSubstream,
    AdditionalService,
    TransientProcessing,
    AdaptiveHybridTransform,
    EnhancedCoupling,
}

#[derive(Debug, Error)]
pub enum Ac3Error {
    #[cfg(feature = "decode")]
    #[error("Enhanced AC-3 block inspection cancelled")]
    Cancelled,
    #[cfg(feature = "decode")]
    #[error("unsupported Enhanced AC-3 coding tool {0:?}")]
    UnsupportedEac3(Eac3Feature),
    #[error("AC-3 wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid AC-3 sync word {0:#06x}, expected 0x0b77")]
    SyncWord(u16),
    #[error("unsupported AC-3 bitstream id {0}, expected 0..=8")]
    UnsupportedBsid(u8),
    #[error("unsupported Enhanced AC-3 bitstream id {0}, expected 11..=16")]
    UnsupportedEac3Bsid(u8),
    #[error("Enhanced AC-3 {field} declares an invalid extent of {value} bits")]
    EnhancedExtent { field: &'static str, value: usize },
    #[error(
        "Enhanced AC-3 substreams use inconsistent sample rates ({actual} Hz, expected {expected} Hz)"
    )]
    SubstreamRate { expected: u32, actual: u32 },
    #[error(
        "Enhanced AC-3 channel map {map:#06x} describes {actual} channels, expected {expected}"
    )]
    ChannelMap { map: u16, actual: u8, expected: u8 },
    #[error("Enhanced AC-3 programme ID {id} exceeds {max}")]
    ProgramId { id: u8, max: u8 },
    #[error("Enhanced AC-3 programme {} is absent ({available} available)", .id.get())]
    MissingProgram {
        id: crate::Eac3ProgramId,
        available: u8,
    },
    #[error("Enhanced AC-3 dependent frames {first} and {second} both supply {}", .channel.symbol())]
    ConflictingChannel {
        first: usize,
        second: usize,
        channel: crate::Channel,
    },
    #[error("Enhanced AC-3 programme {} exceeds {max} output channels", .id.get())]
    ProgramChannels {
        id: crate::Eac3ProgramId,
        max: usize,
    },
    #[error("Enhanced AC-3 frame {frame}: {field} is {actual}, expected {expected}")]
    Packet {
        frame: usize,
        field: &'static str,
        actual: u32,
        expected: u32,
    },
    #[error("invalid AC-3 {field} {value}, expected 0..={max}")]
    InvalidField {
        field: &'static str,
        value: u8,
        max: u8,
    },
    #[error("AC-3 auxiliary data claims {bits} bits, only {available} bits follow BSI")]
    InvalidAuxLength { bits: u16, available: usize },
    #[cfg(feature = "decode")]
    #[error("invalid AC-3 block {block} field {field} ({value})")]
    Block {
        block: u8,
        field: &'static str,
        value: i32,
    },
    #[error("AC-3 CRC {part} failed, residue {residue:#06x}")]
    Crc { part: u8, residue: u16 },
}

impl Diagnostic for Ac3Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            #[cfg(feature = "decode")]
            Self::Cancelled => reason!("eac3.cancelled"),
            #[cfg(feature = "decode")]
            Self::UnsupportedEac3(tool) => {
                let feature = match tool {
                    Eac3Feature::DependentSubstream => "dependent_substream",
                    Eac3Feature::AdditionalService => "additional_service",
                    Eac3Feature::TransientProcessing => "transient_processing",
                    Eac3Feature::AdaptiveHybridTransform => "adaptive_hybrid_transform",
                    Eac3Feature::EnhancedCoupling => "enhanced_coupling",
                };
                reason!("eac3.unsupported_tool", feature)
            }
            Self::Wire(ref cause) => return cause.diagnostic(),
            Self::SyncWord(value) => reason!("ac3.sync_word", value),
            Self::UnsupportedBsid(bsid) => reason!("ac3.unsupported_bsid", bsid),
            Self::UnsupportedEac3Bsid(bsid) => reason!("eac3.unsupported_bsid", bsid),
            Self::EnhancedExtent { field, value } => reason!("eac3.extent", field, bits = value),
            Self::SubstreamRate { expected, actual } => {
                reason!("eac3.sample_rate", expected, actual)
            }
            Self::ChannelMap {
                map,
                actual,
                expected,
            } => reason!("eac3.channel_map", map, actual, expected),
            Self::ProgramId { id, max } => reason!("eac3.program_id", id, max),
            Self::MissingProgram { id, available } => {
                reason!("eac3.missing_program", id = id.get(), available)
            }
            Self::ConflictingChannel {
                first,
                second,
                channel,
            } => reason!(
                "eac3.conflicting_channel",
                first,
                second,
                speaker = channel.symbol()
            ),
            Self::ProgramChannels { id, max } => {
                reason!("eac3.program_channels", id = id.get(), max)
            }
            Self::Packet {
                frame,
                field,
                actual,
                expected,
            } => reason!("eac3.packet", frame, field, actual, expected),
            Self::InvalidField { field, value, max } => {
                reason!("ac3.invalid_field", field, value, max)
            }
            Self::InvalidAuxLength { bits, available } => {
                reason!("ac3.aux_length", bits, available)
            }
            #[cfg(feature = "decode")]
            Self::Block {
                block,
                field,
                value,
            } => reason!("ac3.block", block, field, value),
            Self::Crc { part, residue } => reason!("ac3.crc", part, residue),
        })
    }
}
