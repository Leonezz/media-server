//! USAC SBR signalling. A dependent frame can reuse the last complete
//! header, change only its info, or replace both. A cold read never
//! assumes that the configuration defaults were selected.
use super::{AACCodecError, AACCodecResult};
use crate::mpeg4_configuration::{
    sbr_header::{BsHeaderExtra1, BsHeaderExtra2, reader::read_header_extras},
    usac_specific_config::SbrConfig,
};
use wire_codec::{BitCursor, InspectLabel, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.bs_pvc_mode", spec = media_standards::ISO_23003_3_2020, clause = "Table 101", reserved = 3)]
#[repr(u8)]
pub enum PvcMode {
    Off = 0,
    Mode1 = 1,
    Mode2 = 2,
}

impl TryFrom<u8> for PvcMode {
    type Error = AACCodecError;
    fn try_from(raw: u8) -> AACCodecResult<Self> {
        match raw {
            0 => Ok(Self::Off),
            1 => Ok(Self::Mode1),
            2 => Ok(Self::Mode2),
            _ => Err(AACCodecError::InvalidSyntax("reserved USAC PVC mode")),
        }
    }
}

impl From<PvcMode> for u8 {
    fn from(value: PvcMode) -> Self {
        value as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 45", semantics = "6.2.12.2")]
pub struct SbrInfo {
    /// Coarse envelope quantization.
    pub bs_amp_res: bool,
    /// Four-bit index into the master frequency table.
    pub bs_xover_band: u8,
    /// Enable high-frequency preprocessing.
    pub bs_sbr_preprocessing: bool,
    /// Absent when PVC is disabled in the configuration.
    #[wire(values = PvcMode, reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.7.2.3", role = constraint))]
    pub bs_pvc_mode: Option<PvcMode>,
}

impl SbrInfo {
    pub(super) fn read(b: &mut impl BitCursor, config: SbrConfig) -> AACCodecResult<Self> {
        let f = &Self::F;
        Ok(Self {
            bs_amp_res: b.bit(f.bs_amp_res)?,
            bs_xover_band: b.u8_bits(f.bs_xover_band, 4)?,
            bs_sbr_preprocessing: b.bit(f.bs_sbr_preprocessing)?,
            bs_pvc_mode: config
                .bs_pvc
                .then(|| b.try_map_bits(f.bs_pvc_mode, 2, |v| PvcMode::try_from(v as u8)))
                .transpose()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id = "usac_sbr_header", spec = media_standards::ISO_23003_3_2020, syntax = "Table 46", semantics = "6.2.12.2")]
#[wire_transient(bs_header_extra_1, doc = "Frequency-scale and noise overrides follow.")]
#[wire_transient(bs_header_extra_2, doc = "Limiter and smoothing overrides follow.")]
pub struct SbrHeader {
    /// Start frequency code.
    pub bs_start_freq: u8,
    /// Stop frequency code.
    pub bs_stop_freq: u8,
    /// Overrides for the frequency and noise parameters.
    pub extra1: Option<BsHeaderExtra1>,
    /// Overrides for the limiter, interpolation and smoothing parameters.
    pub extra2: Option<BsHeaderExtra2>,
}

impl SbrHeader {
    pub(super) fn read(b: &mut impl BitCursor) -> AACCodecResult<Self> {
        let f = &Self::F;
        let bs_start_freq = b.u8_bits(f.bs_start_freq, 4)?;
        let bs_stop_freq = b.u8_bits(f.bs_stop_freq, 4)?;
        let (extra1, extra2) = read_header_extras(
            b,
            f.bs_header_extra_1,
            f.bs_header_extra_2,
            f.extra1,
            f.extra2,
        )?;
        Ok(Self {
            bs_start_freq,
            bs_stop_freq,
            extra1,
            extra2,
        })
    }
}

/// A configured header is selected only by sbrUseDfltHeader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderSource {
    Configured,
    InBand(SbrHeader),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SbrParameters {
    pub info: SbrInfo,
    /// Unknown after a cold info-only update.
    pub header: Option<HeaderSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbrUpdate {
    Reuse(Option<SbrParameters>),
    Info {
        info: SbrInfo,
        previous_header: Option<HeaderSource>,
    },
    Both {
        info: SbrInfo,
        header: HeaderSource,
    },
}

impl SbrUpdate {
    pub fn parameters(self) -> Option<SbrParameters> {
        match self {
            Self::Reuse(previous) => previous,
            Self::Info {
                info,
                previous_header,
            } => Some(SbrParameters {
                info,
                header: previous_header,
            }),
            Self::Both { info, header } => Some(SbrParameters {
                info,
                header: Some(header),
            }),
        }
    }
}
