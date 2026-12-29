//! USAC eSBR control syntax, immediately after the core of an SCE or CPE.
//! SBR channel count depends on the configured MPS mode, independently
//! of the number of core channels and the final speaker layout.
mod grid;
mod header;
pub use grid::{PvcGrid, PvcLength, SbrGrid, SbrTiming};
pub use header::{HeaderSource, PvcMode, SbrHeader, SbrInfo, SbrParameters, SbrUpdate};

use super::{AACCodecError, AACCodecResult, ChannelSlot, position};
use crate::mpeg4_configuration::usac_specific_config::{SbrConfig, StereoConfig};
use std::ops::Range;
use wire_codec::{BitCursor, MsbBitCursor, WireSchema};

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

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "usac_sbr_data", spec = media_standards::ISO_23003_3_2020, syntax = "Table 44", semantics = "6.2.12")]
#[wire_transient(sbr_info_present, doc = "New SBR control parameters follow.")]
#[wire_transient(sbr_header_present, doc = "The header is selected again.")]
#[wire_transient(sbr_use_dflt_header, doc = "Select the default header in SbrConfig.")]
#[wire_scope(sbr_info, doc = "New SBR control parameters.")]
#[wire_scope(sbr_header, doc = "An explicit replacement header.")]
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
    /// None only when an omitted PVC mode prevents locating the grid.
    #[wire(skip)]
    pub timing: Option<SbrTiming>,
}

impl SbrPrefix {
    /// Resolve the selected fields without inventing default-header bits.
    pub fn effective_header(&self) -> Option<SbrHeader> {
        match self.update.parameters()?.header? {
            HeaderSource::InBand(header) => Some(header),
            HeaderSource::Configured => {
                let h = self.slot.config().sbr_dflt_header;
                Some(SbrHeader {
                    bs_start_freq: h.dflt_start_freq,
                    bs_stop_freq: h.dflt_stop_freq,
                    extra1: h.extra1,
                    extra2: h.extra2,
                })
            }
        }
    }

    fn update(
        b: &mut impl BitCursor,
        config: SbrConfig,
        independent: bool,
        previous: Option<SbrParameters>,
    ) -> AACCodecResult<SbrUpdate> {
        let f = &Self::F;
        if !independent && !b.bit(f.sbr_info_present)? {
            return Ok(SbrUpdate::Reuse(previous));
        }
        // Both presence bits precede the info. Independent AUs imply both.
        let replace = independent || b.bit(f.sbr_header_present)?;
        let info = b.scope(f.sbr_info, |b| SbrInfo::read(b, config))?;
        if !replace {
            return Ok(SbrUpdate::Info {
                info,
                previous_header: previous.and_then(|p| p.header),
            });
        }
        let header = if b.bit(f.sbr_use_dflt_header)? {
            HeaderSource::Configured
        } else {
            HeaderSource::InBand(b.scope(f.sbr_header, SbrHeader::read)?)
        };
        Ok(SbrUpdate::Both { info, header })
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
        independent: bool,
        previous: Option<&Self>,
        end: usize,
    ) -> AACCodecResult<Self> {
        let start = position(b, end);
        let config = slot.config();
        let update = Self::update(
            b,
            config,
            independent,
            previous.and_then(|p| p.update.parameters()),
        )?;
        let channels = if !slot.stereo() {
            SbrChannels::Single(Self::patching(b, config, 0)?)
        } else if b.bit(Self::F.bs_coupling)? {
            SbrChannels::Coupled(Self::patching(b, config, 0)?)
        } else {
            SbrChannels::Separate([Self::patching(b, config, 0)?, Self::patching(b, config, 1)?])
        };
        let timing = SbrTiming::read(b, slot, update, channels, independent, previous)?;
        Ok(Self {
            timing,
            bits: start..position(b, end),
            slot,
            update,
            channels,
        })
    }
}
