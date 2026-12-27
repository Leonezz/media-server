//! Enhanced Low Delay configuration, ISO/IEC 14496-3:2019 Table 4.180.
use wire_codec::{InspectLabel, WireSchema};

use super::{
    audio_specific_config::sampling_frequency_index::{SamplingFrequency, SamplingFrequencyIndex},
    sbr_header::SbrHeader,
};
use crate::errors::{AACCodecError, AACCodecResult};

mod reader;
mod spatial;
#[cfg(test)]
mod tests;
mod writer;

pub use spatial::{
    Decorrelation, LdSpatialConfig, Quantization, SpatialResolution, SpatialTree, StereoConfig,
    TemporalShaping,
};

const LENGTH_ESCAPE: usize = 15;
const ADDITIONAL_ESCAPE: usize = 255;
const MAX_LENGTH: usize = LENGTH_ESCAPE + ADDITIONAL_ESCAPE + u16::MAX as usize;
// Bound repeated tiny records as well as their bytes. Extension types need
// not be unique for unrecognised (forward-compatible) configuration data.
const MAX_EXTENSIONS: usize = 256;
const MAX_EXTENSION_BYTES: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "Table 4.180", semantics = "4.5.2")]
#[wire_transient(
    ld_sbr_present_flag,
    doc = "Presence of the low-delay SBR configuration."
)]
#[wire_scope(
    eld_extension,
    doc = "An ELD extension record or its terminating type."
)]
#[wire_transient(eld_ext_type, values = ExtensionType, doc = "Extension discriminator. Zero terminates the list.")]
#[wire_transient(
    eld_ext_len,
    unit = "bytes",
    doc = "Payload length, extended when equal to 15."
)]
#[wire_transient(
    eld_ext_len_add,
    unit = "bytes",
    doc = "First additional length, extended at 255."
)]
#[wire_transient(
    eld_ext_len_add_add,
    unit = "bytes",
    doc = "Final 16-bit length increment."
)]
#[wire_scope(
    ld_spatial_specific_config,
    doc = "Low-delay MPEG Surround configuration."
)]
#[wire_scope(downscale_info, doc = "ELD reduced-delay sampling frequency.")]
pub struct ELDSpecificConfig {
    /// Selects 480 core samples instead of 512.
    pub frame_length_flag: bool,
    /// Virtual codebooks for section data.
    pub aac_section_data_resilience_flag: bool,
    /// Reversible variable-length coding of scalefactors.
    pub aac_scalefactor_data_resilience_flag: bool,
    /// Huffman codeword reordering.
    pub aac_spectral_data_resilience_flag: bool,
    /// Present when SBR data follows the channel elements.
    pub ld_sbr: Option<LdSbr>,
    /// Configuration extensions in physical order. Excludes the terminator.
    #[wire(skip)]
    pub eld_ext_data: Vec<EldExtData>,
}

impl ELDSpecificConfig {
    pub(super) fn retained_heap_bytes(&self) -> usize {
        size_of_val(self.eld_ext_data.as_slice())
            + self
                .eld_ext_data
                .iter()
                .map(EldExtData::retained_heap_bytes)
                .sum::<usize>()
            + self
                .ld_sbr
                .as_ref()
                .map_or(0, |sbr| size_of_val(sbr.ld_sbr_header.as_slice()))
    }

    /// Apply reduced-delay downscaling before the LD-SBR clock multiplier.
    /// An invalid ratio cannot define a PCM clock.
    pub(crate) fn output_rate(&self, core: u32) -> Option<u32> {
        let mut rate = core;
        if let Some(info) = self.eld_ext_data.iter().find_map(|data| match data {
            EldExtData::Downscale(info) => Some(info),
            _ => None,
        }) {
            rate = info.downscaled_sampling_frequency.clock_hz()?;
            if !core.is_multiple_of(rate) {
                return None;
            }
            match core / rate {
                1 | 2 | 4 => {}
                3 if self.frame_length_flag && self.ld_sbr.is_none() => {}
                _ => return None,
            }
        }
        if self
            .ld_sbr
            .as_ref()
            .is_some_and(|sbr| sbr.ld_sbr_sampling_rate)
        {
            rate.checked_mul(2)
        } else {
            Some(rate)
        }
    }

    pub fn spatial(&self) -> Option<&LdSpatialConfig> {
        self.eld_ext_data.iter().find_map(|data| match data {
            EldExtData::Surround(spatial) => Some(spatial),
            _ => None,
        })
    }

    pub(crate) fn validate_layout(&self, layout: u8) -> AACCodecResult<()> {
        if let Some(sbr) = &self.ld_sbr {
            if sbr.ld_sbr_header.len() != LdSbr::header_count(layout)? {
                return Err(AACCodecError::InvalidSyntax(
                    "LD-SBR header count does not match channelConfiguration",
                ));
            }
            sbr.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "Table 4.180", semantics = "4.6.18")]
pub struct LdSbr {
    /// Zero selects the core rate, one selects twice that rate.
    pub ld_sbr_sampling_rate: bool,
    /// In-band LD-SBR payloads include CRC protection.
    pub ld_sbr_crc_flag: bool,
    /// LD-SBR frequency configurations in coded element order.
    pub ld_sbr_header: Vec<SbrHeader>,
}

impl LdSbr {
    // ld_sbr_header() has its own layout table. In particular the GA
    // element order of 22.2 (index 13) cannot determine an ELD header count.
    fn header_count(layout: u8) -> AACCodecResult<usize> {
        match layout {
            1 | 2 => Ok(1),
            3 => Ok(2),
            4..=6 => Ok(3),
            7 | 11 | 12 | 14 => Ok(4),
            _ => Err(AACCodecError::InvalidSyntax(
                "indeterminate LD-SBR header count",
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.eld_ext_type", spec = media_standards::ISO_14496_3_2019, clause = "Table 4.180")]
#[repr(u8)]
pub enum ExtensionType {
    #[inspect(label = "ELDEXT_TERM")]
    End = 0,
    #[inspect(label = "ELDEXT_SAOC")]
    Saoc = 1,
    #[inspect(label = "ELDEXT_LDSAC")]
    Surround = 2,
    #[inspect(label = "ELDEXT_DOWNSCALEINFO")]
    Downscale = 3,
    #[inspect(range = 4..=15, status = reserved)]
    Reserved(u8),
}

impl TryFrom<u8> for ExtensionType {
    type Error = AACCodecError;
    fn try_from(value: u8) -> AACCodecResult<Self> {
        match value {
            0 => Ok(Self::End),
            1 => Ok(Self::Saoc),
            2 => Ok(Self::Surround),
            3 => Ok(Self::Downscale),
            4..=15 => Ok(Self::Reserved(value)),
            _ => Err(AACCodecError::InvalidSyntax("invalid ELD extension type")),
        }
    }
}

impl From<ExtensionType> for u8 {
    fn from(kind: ExtensionType) -> Self {
        match kind {
            ExtensionType::End => 0,
            ExtensionType::Saoc => 1,
            ExtensionType::Surround => 2,
            ExtensionType::Downscale => 3,
            ExtensionType::Reserved(value) => value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EldExtData {
    Saoc(ExtensionBytes),
    Surround(LdSpatialConfig),
    Downscale(DownscaleInfo),
    Reserved { code: u8, data: ExtensionBytes },
}

impl EldExtData {
    // Typed fields live in the record itself. Only the remaining external
    // payload is allocated separately, regardless of its encoded length.
    fn retained_heap_bytes(&self) -> usize {
        match self {
            Self::Saoc(bytes) | Self::Reserved { data: bytes, .. } => bytes.other_byte.len(),
            Self::Surround(config) => config.additional.other_byte.len(),
            Self::Downscale(_) => 0,
        }
    }

    pub fn kind(&self) -> ExtensionType {
        match self {
            Self::Saoc(_) => ExtensionType::Saoc,
            Self::Surround(_) => ExtensionType::Surround,
            Self::Downscale(_) => ExtensionType::Downscale,
            Self::Reserved { code, .. } => ExtensionType::Reserved(*code),
        }
    }
}

/// Byte-oriented data belonging to an external coding layer or a future extension.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "Table 4.180", semantics = "4.5.2")]
#[wire_scope(octet, doc = "One octet relative to the unaligned extension start.")]
pub struct ExtensionBytes {
    /// Original configuration octets in transmission order.
    #[wire(hex)]
    pub other_byte: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "Table 4.180", semantics = "4.5.2")]
#[wire_transient(fill_nibble, doc = "Four zero bits after downscaledSamplingFrequency.")]
#[wire_transient(downscaled_sampling_frequency_index, values = SamplingFrequencyIndex, doc = "Reduced-delay sampling frequency index, or an escape followed by an explicit rate.")]
pub struct DownscaleInfo {
    /// Sampling rate at the reduced delay. Only an escape carries a 24-bit field.
    #[wire(unit = "Hz")]
    pub downscaled_sampling_frequency: SamplingFrequency,
}

/// One budget for the variable-length configuration list on both paths.
#[derive(Default)]
struct ExtensionBudget {
    count: usize,
    bytes: usize,
    mode: Option<ExtensionType>,
}

impl ExtensionBudget {
    /// These checks depend only on the discriminator. Report conflicts
    /// before attempting to read another field from a truncated record.
    fn check_kind(&self, kind: ExtensionType) -> AACCodecResult<()> {
        if self.count == MAX_EXTENSIONS {
            return Err(AACCodecError::InvalidSyntax(
                "ELD configuration extension count exceeded",
            ));
        }
        match kind {
            // The reduced-delay and LD-MPS configurations require
            // different filterbank time alignment.
            ExtensionType::Surround | ExtensionType::Downscale if self.mode.is_some() => {
                Err(AACCodecError::InvalidSyntax(
                    "duplicate or incompatible ELD configuration extension",
                ))
            }
            ExtensionType::Reserved(code) if !(4..=15).contains(&code) => Err(
                AACCodecError::InvalidSyntax("invalid reserved ELD extension type"),
            ),
            _ => Ok(()),
        }
    }

    fn consume(&mut self, kind: ExtensionType, length: usize) -> AACCodecResult<()> {
        if length > MAX_LENGTH || length > MAX_EXTENSION_BYTES - self.bytes {
            return Err(AACCodecError::InvalidSyntax(
                "ELD configuration extension budget exceeded",
            ));
        }
        match kind {
            ExtensionType::Surround if length >= 2 => self.mode = Some(kind),
            ExtensionType::Downscale if matches!(length, 1 | 4) => self.mode = Some(kind),
            ExtensionType::Surround | ExtensionType::Downscale => {
                return Err(AACCodecError::InvalidSyntax("invalid ELD extension length"));
            }
            _ => {}
        }
        self.count += 1;
        self.bytes += length;
        Ok(())
    }
}
