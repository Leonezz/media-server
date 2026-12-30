//! USAC SBR signalling. A dependent frame can reuse the last complete
//! header, change only its info, or replace both. A cold read never
//! assumes that the configuration defaults were selected.
use super::{AACCodecError, AACCodecResult, SbrHistory, SbrPrefix};
use crate::mpeg4_configuration::{
    sbr_header::{
        BandError, BandMode, BandParameters, BsHeaderExtra1, BsHeaderExtra2, SbrFrequencies,
        reader::read_header_extras,
    },
    usac_specific_config::{FrameLength, SbrConfig, UsacConfig},
};
use std::sync::Arc;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 44", semantics = "6.2.12")]
pub struct SbrParameters {
    /// SBR control parameters.
    #[wire(rename = "sbr_info")]
    pub info: SbrInfo,
    /// Unknown after a cold info-only update.
    #[wire(rename = "sbr_header")]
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

impl SbrParameters {
    pub(super) fn bands(self, config: SbrConfig) -> Option<BandParameters> {
        Some(self.header?.resolve(config).band_parameters(self.info))
    }
}

impl HeaderSource {
    fn resolve(self, config: SbrConfig) -> SbrHeader {
        match self {
            Self::InBand(header) => header,
            Self::Configured => {
                let h = config.sbr_dflt_header;
                SbrHeader {
                    bs_start_freq: h.dflt_start_freq,
                    bs_stop_freq: h.dflt_stop_freq,
                    extra1: h.extra1,
                    extra2: h.extra2,
                }
            }
        }
    }
}

impl SbrHeader {
    fn frequencies(
        self,
        config: &UsacConfig,
        info: SbrInfo,
    ) -> Result<Arc<SbrFrequencies>, BandError> {
        let mode = match config.frame_length() {
            FrameLength::Sbr2To1 | FrameLength::Sbr8To3 => BandMode::Usac,
            FrameLength::Sbr4To1 => BandMode::Usac4To1,
            FrameLength::Core768 | FrameLength::Core1024 => return Err(BandError::Range),
        };
        mode.derive(config.frequency().hz(), self.band_parameters(info))
            .map(Arc::new)
    }

    pub(crate) fn band_parameters(self, info: SbrInfo) -> BandParameters {
        BandParameters {
            start: self.bs_start_freq,
            stop: self.bs_stop_freq,
            crossover: info.bs_xover_band,
            extra1: self.extra1.unwrap_or_default(),
        }
    }
}

fn invalid_bands(err: BandError) -> AACCodecError {
    AACCodecError::InvalidSyntax(match err {
        BandError::Start => "invalid USAC SBR start frequency",
        BandError::Range => "invalid USAC SBR frequency range",
        BandError::Master => "invalid USAC SBR master frequency table",
        BandError::Crossover => "invalid USAC SBR crossover band",
        BandError::Noise => "invalid USAC SBR noise frequency table",
    })
}

impl SbrPrefix {
    /// Resolve the selected fields without inventing default-header bits.
    pub fn effective_header(&self) -> Option<SbrHeader> {
        Some(
            self.update
                .parameters()?
                .header?
                .resolve(self.slot.config()),
        )
    }

    pub(super) fn update(
        b: &mut impl BitCursor,
        config: &UsacConfig,
        sbr: SbrConfig,
        independent: bool,
        previous: Option<&SbrHistory>,
    ) -> AACCodecResult<(SbrUpdate, Option<Arc<SbrFrequencies>>)> {
        let f = &Self::F;
        let prior = previous.and_then(|p| p.parameters);
        let inherited = previous.and_then(|p| p.frequencies.as_ref());
        if !independent && !b.bit(f.sbr_info_present)? {
            return Ok((SbrUpdate::Reuse(prior), inherited.cloned()));
        }
        // Both presence bits precede the info. Independent AUs imply both.
        let replace = independent || b.bit(f.sbr_header_present)?;
        let previous_header = prior.and_then(|p| p.header);
        let (info, bands) = b.scope(SbrParameters::F.info, |b| {
            let info = SbrInfo::read(b, sbr)?;
            // For info-only updates the crossover is the only field
            // that can change the inherited grid.
            let bands = match (replace, previous_header) {
                (false, Some(_))
                    if prior.is_some_and(|p| p.info.bs_xover_band == info.bs_xover_band) =>
                {
                    inherited.cloned()
                }
                (false, Some(header)) => Some(
                    header
                        .resolve(sbr)
                        .frequencies(config, info)
                        .map_err(|e| b.field_error(SbrInfo::F.bs_xover_band, invalid_bands(e)))?,
                ),
                _ => None,
            };
            Ok::<_, AACCodecError>((info, bands))
        })?;
        if !replace {
            return Ok((
                SbrUpdate::Info {
                    info,
                    previous_header,
                },
                bands,
            ));
        }
        let (header, bands) = if b.bit(f.sbr_use_dflt_header)? {
            let h = HeaderSource::Configured;
            (h, h.resolve(sbr).frequencies(config, info))
        } else {
            b.scope(SbrParameters::F.header, |b| {
                let h = SbrHeader::read(b)?;
                let bands = h.frequencies(config, info);
                if let Err(e) = bands
                    && e != BandError::Crossover
                {
                    let f = &SbrHeader::F;
                    let field = match e {
                        BandError::Start => f.bs_start_freq,
                        BandError::Range => f.bs_stop_freq,
                        // Only extra1 can change the grid, never the limiter fields.
                        _ if h.extra1.is_some() => f.extra1,
                        _ => f.bs_header_extra_1,
                    };
                    return Err(b.field_error(field, invalid_bands(e)));
                }
                Ok::<_, AACCodecError>((HeaderSource::InBand(h), bands))
            })?
        };
        // The crossover belongs to the preceding sbr_info, regardless
        // of which header supplied its master table.
        let bands = bands.map_err(|e| {
            let field = if e == BandError::Crossover {
                SbrParameters::F.info
            } else {
                f.sbr_use_dflt_header
            };
            b.field_error(field, invalid_bands(e))
        })?;
        Ok((SbrUpdate::Both { info, header }, Some(bands)))
    }
}
