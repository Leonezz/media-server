//! USAC eSBR control syntax, immediately after the core of an SCE or CPE.
//! SBR channel count depends on the configured MPS mode, independently
//! of the number of core channels and the final speaker layout.
mod grid;
mod header;
mod levels;
mod pvc;
pub use grid::{PvcGrid, PvcLength, SbrGrid, SbrTiming};
pub use header::{HeaderSource, PvcMode, SbrHeader, SbrInfo, SbrParameters, SbrUpdate};
pub use levels::{EnvelopeData, InterTesMode, SbrEnvelope, SbrPayload, SbrSinusoids};
pub use pvc::{PvcDivision, PvcEnvelope, PvcSegment};

use super::{AACCodecError, AACCodecResult, ChannelSlot, position};
use crate::{
    mpeg4_configuration::{
        sbr_header::SbrFrequencies,
        usac_specific_config::{SbrConfig, StereoConfig, UsacConfig},
    },
    sbr::{InverseFiltering, SbrInput},
};
use std::{ops::Range, sync::Arc};
use wire_codec::{BitCursor, FieldSpec, MsbBitCursor, SyntaxValue, WireSchema};

struct Usac;
impl SbrInput for Usac {
    type Error = AACCodecError;
    fn number(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: u32,
    ) -> AACCodecResult<u8> {
        Ok(b.u8_bits(field, width)?)
    }
    fn flag(&mut self, b: &mut impl BitCursor, field: FieldSpec) -> AACCodecResult<bool> {
        Ok(b.bit(field)?)
    }
    fn invalid(
        &self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        _width: u32,
        _value: u8,
        reason: &'static str,
    ) -> Self::Error {
        b.field_error(field, AACCodecError::InvalidSyntax(reason))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SbrSlot {
    Single(SbrConfig),
    Pair(SbrConfig, StereoConfig),
}

impl SbrSlot {
    fn config(self) -> SbrConfig {
        match self {
            Self::Single(c) | Self::Pair(c, _) => c,
        }
    }

    fn stereo(self) -> bool {
        matches!(
            self,
            Self::Pair(_, StereoConfig::Regular | StereoConfig::ResidualStereoSbr)
        )
    }
}

impl ChannelSlot<'_> {
    pub(super) fn sbr(self) -> Option<SbrSlot> {
        match self {
            Self::Single(ch) => ch.sbr_config.map(SbrSlot::Single),
            Self::Pair(pair) => Some(SbrSlot::Pair(
                pair.channel.sbr_config?,
                pair.stereo_config_index?,
            )),
            Self::Lfe => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 48", reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 49", role = syntax), semantics = "6.2.12.2")]
#[wire_transient(sbr_pitch_in_bins_flag, doc = "An explicit pitch follows.")]
pub struct HarmonicPatching {
    /// Oversample the harmonic transposer.
    pub sbr_oversampling_flag: bool,
    /// Explicit pitch, distinguishing an absent field from a coded zero.
    pub sbr_pitch_in_bins: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Patching {
    /// No harmonic transposer enabled in SbrConfig.
    Implicit,
    /// Explicitly use ordinary SBR patching.
    Conventional,
    Harmonic(HarmonicPatching),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbrChannels {
    Single(Patching),
    Coupled(Patching),
    Separate([Patching; 2]),
}

impl SbrChannels {
    /// Each grid selects its own patching. Coupled channels share a grid.
    pub(crate) fn patching(&self) -> &[Patching] {
        match self {
            Self::Single(mode) | Self::Coupled(mode) => std::slice::from_ref(mode),
            Self::Separate(modes) => modes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "usac_sbr_data", spec = media_standards::ISO_23003_3_2020, syntax = "Table 44", semantics = "6.2.12")]
#[wire_transient(sbr_info_present, doc = "New SBR control parameters follow.")]
#[wire_transient(sbr_header_present, doc = "The header is selected again.")]
#[wire_transient(sbr_use_dflt_header, doc = "Select the default header in SbrConfig.")]
#[wire_transient(
    bs_coupling,
    syntax = "Table 49",
    doc = "Use one grid for both SBR channels."
)]
#[wire_scope(patching, syntax = "Table 48", reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 49", role = syntax), doc = "Patching choice for one channel or a coupled pair.")]
#[wire_transient(
    sbr_patching_mode,
    syntax = "Table 48", reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 49", role = syntax),
    doc = "Select ordinary or harmonic patching."
)]
pub struct SbrPrefix {
    #[wire(skip)]
    pub bits: Range<usize>,
    // Keep only the SBR configuration used by this element. It determines
    // the default header and whether inherited controls remain applicable.
    #[wire(skip)]
    pub(super) slot: SbrSlot,
    #[wire(skip)]
    pub update: SbrUpdate,
    #[wire(skip)]
    pub channels: SbrChannels,
    #[wire(skip)]
    pub progress: SbrProgress,
}

/// Only inherited controls participate in the next AU. The band table
/// is immutable and already shared by dependent spectra.
#[derive(Clone)]
pub(super) struct SbrHistory {
    parameters: Option<SbrParameters>,
    frequencies: Option<Arc<SbrFrequencies>>,
    grid: Option<LastGrid>,
}

#[derive(Clone, Copy)]
struct LastGrid {
    overhang: u8,
    envelope: LastEnvelope,
}

#[derive(Clone, Copy)]
enum LastEnvelope {
    // Only the effective step matters for the next time difference.
    // Keep the two sides separately, even when the current grid is shared.
    Standard([Option<bool>; 2]),
    Pvc(Option<u8>),
}

#[derive(Clone, Copy)]
struct SbrContext<'a> {
    slot: SbrSlot,
    independent: bool,
    previous: Option<&'a SbrHistory>,
}

impl SbrPrefix {
    /// HBE reserves one frame of lookahead even on a conventional AU.
    #[cfg(feature = "decode")]
    pub(crate) fn delays_core(&self) -> bool {
        self.slot.config().harmonic_sbr
    }

    pub(super) fn history(&self) -> SbrHistory {
        let spectral = self.spectrum();
        let grid = self.timing().and_then(|t| {
            let g = t.grids.first()?;
            let envelope = match g {
                SbrGrid::Envelope(_) => LastEnvelope::Standard(
                    [g, t.grids.get(1).unwrap_or(g)].map(|grid| grid.coarse(self.update)),
                ),
                SbrGrid::Pvc(_) => {
                    LastEnvelope::Pvc(spectral.and_then(|s| match s.payload.envelopes.first()? {
                        EnvelopeData::Pvc(pvc) => pvc.last_id(),
                        _ => None,
                    }))
                }
            };
            Some(LastGrid {
                overhang: g.overhang(),
                envelope,
            })
        });
        SbrHistory {
            parameters: self.update.parameters(),
            frequencies: spectral.map(|s| Arc::clone(&s.frequencies)),
            grid,
        }
    }

    pub fn timing(&self) -> Option<&SbrTiming> {
        match &self.progress {
            SbrProgress::NeedsPreviousInfo => None,
            SbrProgress::NeedsPreviousHeader(timing) => Some(timing),
            SbrProgress::Spectral(data) => Some(&data.timing),
        }
    }

    pub fn spectrum(&self) -> Option<&SbrSpectralData> {
        match &self.progress {
            SbrProgress::Spectral(data) => Some(data),
            _ => None,
        }
    }

    fn patching(b: &mut impl BitCursor, config: SbrConfig, index: u32) -> AACCodecResult<Patching> {
        if !config.harmonic_sbr {
            return Ok(Patching::Implicit);
        }
        let f = &Self::F;
        b.scope_indexed(f.patching, index, |b| {
            if b.bit(f.sbr_patching_mode)? {
                return Ok(Patching::Conventional);
            }
            let f = &HarmonicPatching::F;
            Ok(Patching::Harmonic(HarmonicPatching {
                sbr_oversampling_flag: b.bit(f.sbr_oversampling_flag)?,
                sbr_pitch_in_bins: b
                    .bit(f.sbr_pitch_in_bins_flag)?
                    .then(|| b.u8_bits(f.sbr_pitch_in_bins, 7))
                    .transpose()?,
            }))
        })
    }

    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        slot: SbrSlot,
        active: &UsacConfig,
        independent: bool,
        previous: Option<&SbrHistory>,
        end: usize,
    ) -> AACCodecResult<Self> {
        let start = position(b, end);
        let config = slot.config();
        let (update, frequencies) = Self::update(b, active, config, independent, previous)?;
        let channels = if !slot.stereo() {
            SbrChannels::Single(Self::patching(b, config, 0)?)
        } else if b.bit(Self::F.bs_coupling)? {
            SbrChannels::Coupled(Self::patching(b, config, 0)?)
        } else {
            SbrChannels::Separate([Self::patching(b, config, 0)?, Self::patching(b, config, 1)?])
        };
        let context = SbrContext {
            slot,
            independent,
            previous,
        };
        let timing = SbrTiming::read(b, context, update, channels)?;
        let progress = SbrProgress::read(b, context, update, timing, frequencies)?;
        Ok(Self {
            progress,
            bits: start..position(b, end),
            slot,
            update,
            channels,
        })
    }
}

/// The first field that cannot be located without the previous frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SbrProgress {
    NeedsPreviousInfo,
    NeedsPreviousHeader(SbrTiming),
    Spectral(SbrSpectralData),
}

/// The retained tables are immutable and can be reused by dependent AUs.
/// The number of filter sets follows the grids, not the direction lists.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020, syntax="Table 48",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 49",role=syntax),semantics="7.5.1.2")]
#[wire_computed(
    previous_sbr_header_missing,
    local,
    doc = "The header that determines the noise bands is unavailable."
)]
pub struct SbrSpectralData {
    #[wire(skip)]
    pub timing: SbrTiming,
    #[wire(skip)]
    pub frequencies: Arc<SbrFrequencies>,
    /// Inverse filtering modes for one or two SBR grids.
    #[wire(rename = "sbr_invf")]
    pub inverse_filtering: Vec<InverseFiltering>,
    #[wire(skip)]
    pub payload: SbrPayload,
}

impl SbrProgress {
    fn read(
        b: &mut impl MsbBitCursor,
        context: SbrContext<'_>,
        update: SbrUpdate,
        timing: Option<SbrTiming>,
        frequencies: Option<Arc<SbrFrequencies>>,
    ) -> AACCodecResult<Self> {
        let Some(timing) = timing else {
            return Ok(Self::NeedsPreviousInfo);
        };
        let f = &SbrSpectralData::F;
        let (Some(frequencies), Some(params)) = (frequencies, update.parameters()) else {
            b.computed(f.previous_sbr_header_missing, || {
                (SyntaxValue::Bool(true), None)
            });
            return Ok(Self::NeedsPreviousHeader(timing));
        };
        let mut inverse_filtering = Vec::with_capacity(timing.grids.len());
        for i in 0..timing.grids.len() {
            inverse_filtering.push(b.scope_indexed(f.inverse_filtering, i as u32, |b| {
                InverseFiltering::read(b, &mut Usac, &frequencies)
            })?);
        }
        let payload = SbrPayload::read(b, context, params.info, &timing, &frequencies)?;
        Ok(Self::Spectral(SbrSpectralData {
            timing,
            frequencies,
            inverse_filtering,
            payload,
        }))
    }
}
