//! Configuration and per-access-unit limits of the native core synthesis
//! path. Syntax inspection can use these without linking the filterbank.
use super::{
    ChannelPrefix, CoreElement, CoreMode, Division, Extension, FdChannel, FrameContext,
    FrameElement, FrameEnd, LpdPrefix, LpdTail, Patching, PitchLag, SbrPrefix, SecondChannel,
    UsacConfig, UsacFrame,
    extension::PreRoll,
    history::{ChannelState, Side},
};
use crate::mpeg4_configuration::usac_specific_config::{
    Element, ExtensionType, Mps212Config, StereoConfig, TemporalShaping,
};
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum UnsupportedTool {
    #[error("linear prediction outside the supported core clock range")]
    LpdRate,
    #[error("a transition without a complete linear prediction tail")]
    CoreTransition,
    #[error("forward aliasing cancellation")]
    Fac,
    #[error("fragmented audio pre-roll")]
    FragmentedPreRoll,
    #[error("pre-roll configuration change")]
    ConfigurationChange,
    #[error("a harmonic SBR grid beyond the supported transposition range")]
    HarmonicSbr,
    #[error("more than {limit} conventional SBR patches")]
    SbrPatchCount { limit: usize },
}

/// Spatial configurations that need an additional signal path.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum MpsLimit {
    #[error("two SBR inputs")]
    StereoSbr,
    #[error("pseudo-L/R rotation")]
    PseudoLr,
    #[error("{0} residual bands")]
    ResidualBands(u8),
    #[error("inter-channel phase coding")]
    Phase,
    #[error("{0:?} temporal shaping")]
    TemporalShaping(TemporalShaping),
}

impl MpsLimit {
    fn for_config(mode: StereoConfig, spatial: &Mps212Config) -> Option<Self> {
        if mode == StereoConfig::ResidualStereoSbr {
            return Some(Self::StereoSbr);
        }
        if let Some(residual) = spatial.residual {
            if residual.bs_pseudo_lr {
                return Some(Self::PseudoLr);
            }
            if residual.bs_residual_bands != 0 {
                return Some(Self::ResidualBands(residual.bs_residual_bands));
            }
        }
        if spatial.bs_phase_coding {
            return Some(Self::Phase);
        }
        (spatial.bs_temp_shape_config != TemporalShaping::Off)
            .then_some(Self::TemporalShaping(spatial.bs_temp_shape_config))
    }
}

/// A recognized coding choice. Damaged data and missing references are
/// decode failures, never a reason to disable an otherwise usable track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SynthesisLimit {
    #[error("USAC stereo configuration {mode:?} requires {tool}")]
    Mps { mode: StereoConfig, tool: MpsLimit },
    #[error("USAC time-warped MDCT is unsupported")]
    TimeWarp,
    #[error("USAC extension {0:?} is unsupported")]
    Extension(ExtensionType),
    #[error("USAC output layout is incomplete or mismatched")]
    Layout,
    #[error("USAC element at bit {bit} requires {tool}")]
    Unsupported { bit: usize, tool: UnsupportedTool },
}

impl Diagnostic for SynthesisLimit {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Mps { mode, tool } => {
                let index = u8::from(mode);
                match tool {
                    MpsLimit::ResidualBands(bands) => {
                        reason!("aac.usac.mps.residual", index, bands)
                    }
                    MpsLimit::PseudoLr => reason!("aac.usac.mps.pseudo_lr", index),
                    MpsLimit::StereoSbr => reason!("aac.usac.mps.stereo_sbr", index),
                    MpsLimit::Phase => reason!("aac.usac.mps.phase", index),
                    MpsLimit::TemporalShaping(shape) => reason!(
                        "aac.usac.mps.temporal_shaping",
                        index,
                        shape = u8::from(shape)
                    ),
                }
            }
            Self::TimeWarp => reason!("aac.usac.time_warp"),
            Self::Extension(kind) => reason!("aac.usac.extension", kind = u32::from(kind)),
            Self::Layout => reason!("aac.usac.layout"),
            Self::Unsupported { bit, tool } => {
                let label = match tool {
                    UnsupportedTool::LpdRate => "lpd_rate",
                    UnsupportedTool::CoreTransition => "core_transition",
                    UnsupportedTool::Fac => "fac",
                    UnsupportedTool::FragmentedPreRoll => "fragmented_pre_roll",
                    UnsupportedTool::ConfigurationChange => "configuration_change",
                    UnsupportedTool::HarmonicSbr => "harmonic_sbr",
                    UnsupportedTool::SbrPatchCount { limit } => {
                        return Some(reason!("aac.usac.sbr_patch_limit", bit, limit));
                    }
                };
                reason!("aac.usac.unsupported_tool", bit, tool = label)
            }
        })
    }
}

impl UsacConfig {
    /// Configuration-only gate. The core domain and transitions can still
    /// change per access unit, even for an unchanged sample description.
    pub fn check_synthesis(&self) -> Result<(), SynthesisLimit> {
        for element in self.elements() {
            let channel = match element {
                Element::Single(ch) => ch,
                Element::Pair(pair) => {
                    if let Some(spatial) = pair.mps212_config {
                        let mode = pair.stereo_config_index.ok_or(SynthesisLimit::Layout)?;
                        if let Some(tool) = MpsLimit::for_config(mode, &spatial) {
                            return Err(SynthesisLimit::Mps { mode, tool });
                        }
                    }
                    &pair.channel
                }
                Element::Lfe => continue,
                Element::Extension(ext) => match ext.usac_ext_element_type {
                    ExtensionType::Fill | ExtensionType::AudioPreRoll => continue,
                    kind => return Err(SynthesisLimit::Extension(kind)),
                },
            };
            if channel.usac_core_config.tw_mdct {
                return Err(SynthesisLimit::TimeWarp);
            }
        }
        if self.output_channels().is_none() {
            return Err(SynthesisLimit::Layout);
        }
        Ok(())
    }
}

/// Decoder actions selected for one outer AU. An empty child list can
/// still require a fade-in. Continuous playback uses neither action.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SynthesisPriming<'a> {
    /// Synthesize these access units in order without delivering their PCM.
    pub access_units: &'a [UsacFrame],
    /// Physical offset of an active applyCrossfade flag in the outer AU.
    pub fade_in_bit: Option<usize>,
}

/// How a decoder can enter an access unit. Tool support is reported
/// separately because a dependent AU may still be valid in sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SynthesisEntry {
    /// Requires a continuous predecessor.
    Dependent,
    /// Can start with a new binding's initial filterbank state.
    Initial,
    /// Includes an independent pre-roll usable after interrupted playback.
    PreRoll,
}

impl SbrPrefix {
    // Configuration enables optional tools. Only the AU selects
    // harmonic transposition and PVC mode.
    fn unsupported_tool(&self) -> Option<UnsupportedTool> {
        let spectrum = self.spectrum()?;
        self.channels.patching().iter().find_map(|mode| match mode {
            Patching::Implicit | Patching::Conventional => spectrum
                .frequencies
                .patch_limit()
                .map(|limit| UnsupportedTool::SbrPatchCount { limit }),
            Patching::Harmonic(_) => spectrum
                .frequencies
                .harmonic_borders()
                .is_none()
                .then_some(UnsupportedTool::HarmonicSbr),
        })
    }
}

impl UsacFrame {
    /// Check the visible coding tools against the same context used for
    /// parsing. Return the active pre-roll, including a possible startup
    /// fade even when it contains no children. A continuous run with an
    /// unchanged binding ignores the entire pre-roll for synthesis.
    /// Unresolved spectra are not evidence of an unsupported coding tool.
    pub fn synthesis_priming(
        &self,
        context: FrameContext<'_>,
    ) -> Result<SynthesisPriming<'_>, SynthesisLimit> {
        if !self.matches_context(context) {
            return Err(SynthesisLimit::Layout);
        }
        context.config.check_synthesis()?;
        let priming = match Extension::pre_roll(self.elements.first()) {
            PreRoll::Absent => SynthesisPriming::default(),
            PreRoll::Fragment => {
                return Err(SynthesisLimit::Unsupported {
                    bit: self.elements[0].bits().start,
                    tool: UnsupportedTool::FragmentedPreRoll,
                });
            }
            PreRoll::Complete(roll) => {
                if let Some(config) = roll.replacement_for(context.config) {
                    return Err(SynthesisLimit::Unsupported {
                        bit: config.bits.start,
                        tool: UnsupportedTool::ConfigurationChange,
                    });
                }
                if context.has_complete_history() {
                    SynthesisPriming::default()
                } else {
                    SynthesisPriming {
                        access_units: &roll.access_units,
                        fade_in_bit: roll.apply_crossfade.then_some(roll.apply_crossfade_bit),
                    }
                }
            }
        };
        let children = priming.access_units;
        // Embedded children always begin a fresh run, even when a partial
        // syntax predecessor retains the mode of one or more channels.
        let mut previous = if children.is_empty() {
            context
        } else {
            FrameContext::new(context.config)
        };
        for child in children {
            if !child.matches_context(previous) {
                return Err(SynthesisLimit::Layout);
            }
            child.check_tools(previous)?;
            previous = context.with_previous(child);
        }
        self.check_tools(previous)?;
        Ok(priming)
    }

    /// Only an independent AU with embedded children can also be a seek
    /// point. A continuous parse alone cannot establish cold decodability.
    pub fn has_independent_pre_roll(&self) -> bool {
        self.usac_independency_flag
            && matches!(Extension::pre_roll(self.elements.first()),
                PreRoll::Complete(roll) if !roll.access_units.is_empty())
    }

    /// Call on a frame parsed with a fresh `FrameContext`. A warm parse
    /// may have inherited different syntax than the last pre-roll child.
    /// Check the same cold synthesis sequence as the PCM decoder. An
    /// independent AU resets entropy, but only real pre-roll can restore
    /// the overlap lost when a continuous run is interrupted.
    pub fn synthesis_entry(&self, config: &UsacConfig) -> Result<SynthesisEntry, SynthesisLimit> {
        let children = self
            .synthesis_priming(FrameContext::new(config))?
            .access_units;
        for (index, frame) in children.iter().chain(std::iter::once(self)).enumerate() {
            if frame.missing_synthesis_history(index != 0).is_some() {
                return Ok(SynthesisEntry::Dependent);
            }
        }
        if self.usac_independency_flag && !children.is_empty() {
            Ok(SynthesisEntry::PreRoll)
        } else {
            Ok(SynthesisEntry::Initial)
        }
    }

    pub(crate) fn missing_synthesis_history(&self, has_previous: bool) -> Option<usize> {
        if !self.usac_independency_flag && !has_previous {
            Some(self.bits.start)
        } else if self.end != FrameEnd::Aligned {
            Some(self.tail().start)
        } else {
            self.elements.iter().find_map(|element| {
                let FrameElement::Channel { core, mps, .. } = element else {
                    return None;
                };
                if !has_previous && core.element.needs_previous() {
                    return Some(core.bits.start);
                }
                mps.as_deref()
                    .filter(|m| !m.resolved())
                    .map(|m| m.bits.start)
            })
        }
    }

    pub(super) fn check_tools(&self, context: FrameContext<'_>) -> Result<(), SynthesisLimit> {
        for (index, element) in self.elements.iter().enumerate() {
            let FrameElement::Channel { core, sbr, mps } = element else {
                continue;
            };
            let slot = context
                .config
                .elements()
                .get(index)
                .ok_or(SynthesisLimit::Layout)?;
            // Syntax recovery can discard just an invalid predictor.
            // Rendering needs every row in the current frame to fit.
            if let Some(data) = mps {
                let Element::Pair(pair) = slot else {
                    return Err(SynthesisLimit::Layout);
                };
                if !pair
                    .mps212_config
                    .as_ref()
                    .is_some_and(|p| data.matches_config(p, context.config.frame_length()))
                {
                    return Err(SynthesisLimit::Layout);
                }
            }
            if let Some(prefix) = sbr
                && let Some(tool) = prefix.unsupported_tool()
            {
                return Err(SynthesisLimit::Unsupported {
                    bit: prefix.bits.start,
                    tool,
                });
            }
            let bit = core.bits.start;
            let unsupported = |tool| SynthesisLimit::Unsupported { bit, tool };
            let prior = context.core(index);
            let lpd_rate = PitchLag::postfilter_limit(context.config).is_some();
            let check_fd = |channel: Option<&FdChannel>, side| {
                if channel.is_some_and(|fd| fd.fac_data.is_some())
                    && (matches!(&core.element, CoreElement::Lfe(_)) || !lpd_rate)
                {
                    return Err(unsupported(UnsupportedTool::Fac));
                }
                let previous = prior.history(side);
                if previous.mode() == Some(CoreMode::LinearPrediction) {
                    if !previous.complete_core() {
                        return Err(unsupported(UnsupportedTool::CoreTransition));
                    }
                    // A syntax-only predecessor may have been parsed at an
                    // unsupported clock, even when this FD frame omits FAC.
                    if !lpd_rate {
                        return Err(unsupported(UnsupportedTool::LpdRate));
                    }
                }
                Ok(())
            };
            let check_lpd = |channel: Option<&LpdPrefix>, side| {
                if !lpd_rate {
                    return Err(unsupported(UnsupportedTool::LpdRate));
                }
                // A leading LPD FAC between two speech blocks has no
                // adjacent transform from which to obtain its gain.
                if let Some(lpd) = channel
                    && lpd.core_mode_last == CoreMode::LinearPrediction
                    && lpd.fac_data_present
                    && lpd.lpd_mode.divisions()[0] == Division::Acelp
                    && matches!(
                        prior.history(side),
                        ChannelState::Lpd {
                            last: Division::Acelp,
                            ..
                        }
                    )
                {
                    return Err(unsupported(UnsupportedTool::Fac));
                }
                Ok(())
            };
            let check = |channel: &ChannelPrefix, side| match channel {
                ChannelPrefix::FrequencyDomain(fd) => check_fd(Some(&fd.fd_channel_stream), side),
                ChannelPrefix::LinearPrediction(lpd) => check_lpd(Some(lpd), side),
            };
            match &core.element {
                CoreElement::Lfe(channel) => check_fd(Some(channel), Side::First)?,
                CoreElement::Single(channel) => check(channel, Side::First)?,
                CoreElement::Pair { first, second } => {
                    check(first, Side::First)?;
                    // Both modes precede the first spectrum. Even a
                    // stalled left side can reveal a right-side limit.
                    match second {
                        Some(SecondChannel::Stereo(right)) => check_fd(Some(right), Side::Second)?,
                        Some(SecondChannel::Separate(right)) => check(right, Side::Second)?,
                        Some(SecondChannel::Pending(CoreMode::FrequencyDomain)) => {
                            check_fd(None, Side::Second)?
                        }
                        Some(SecondChannel::Pending(CoreMode::LinearPrediction)) => {
                            check_lpd(None, Side::Second)?
                        }
                        None if slot.core_channels() == 1 => {}
                        None => return Err(SynthesisLimit::Layout),
                    }
                }
            }
        }
        Ok(())
    }
}

impl CoreElement {
    fn needs_previous(&self) -> bool {
        // An FD correction is only defined against the preceding ACELP
        // excitation. Entropy independence cannot synthesize that tail.
        let needs = |ch: &ChannelPrefix| match ch {
            ChannelPrefix::FrequencyDomain(fd) => fd.fd_channel_stream.fac_data.is_some(),
            ChannelPrefix::LinearPrediction(lpd) => lpd.needs_previous(),
        };
        match self {
            Self::Single(ch) => needs(ch),
            Self::Pair { first, second } => {
                needs(first)
                    || match second {
                        Some(SecondChannel::Stereo(right)) => right.fac_data.is_some(),
                        Some(SecondChannel::Separate(right)) => needs(right),
                        Some(SecondChannel::Pending(_)) | None => false,
                    }
            }
            Self::Lfe(_) => false,
        }
    }
}

impl LpdPrefix {
    fn needs_previous(&self) -> bool {
        // Entropy independence cannot recreate excitation or filter memory.
        // The initial FD overlap is long, so a short FAC requires a real predecessor.
        self.core_mode_last == CoreMode::LinearPrediction
            || matches!(&self.tail,LpdTail::Complete{transition:Some(t),..} if t.short_fac_flag)
    }
}
