//! Configuration and per-access-unit limits of the native core synthesis
//! path. Syntax inspection can use these without linking the filterbank.
use super::{
    ChannelPrefix, CoreElement, CoreMode, Division, Extension, FdChannel, FrameContext,
    FrameElement, FrameEnd, LpdPrefix, LpdTail, Patching, PitchLag, SbrPrefix, SecondChannel,
    UsacConfig, UsacFrame,
    extension::PreRoll,
    history::{ChannelState, Side},
};
use crate::mpeg4_configuration::usac_specific_config::{Element, ExtensionType, StereoConfig};
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum UnsupportedTool {
    #[error("a switch between ACELP and transform-coded excitation")]
    MixedLpd,
    #[error("linear prediction outside the supported core clock range")]
    LpdRate,
    #[error("a pair with different core domains")]
    MixedCorePair,
    #[error("a transition without a complete linear prediction tail")]
    CoreTransition,
    #[error("forward aliasing cancellation")]
    Fac,
    #[error("fragmented audio pre-roll")]
    FragmentedPreRoll,
    #[error("pre-roll configuration change")]
    ConfigurationChange,
    #[error("pre-roll crossfade")]
    Crossfade,
    #[error("a harmonic SBR grid beyond the supported transposition range")]
    HarmonicSbr,
    #[error("more than {limit} conventional SBR patches")]
    SbrPatchCount { limit: usize },
}

/// A recognized coding choice. Damaged data and missing references are
/// decode failures, never a reason to disable an otherwise usable track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SynthesisLimit {
    #[error("USAC stereo synthesis unavailable for {0:?}")]
    Mps(StereoConfig),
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
            Self::Mps(mode) => reason!("aac.usac.mps", index = u8::from(mode)),
            Self::TimeWarp => reason!("aac.usac.time_warp"),
            Self::Extension(kind) => reason!("aac.usac.extension", kind = u32::from(kind)),
            Self::Layout => reason!("aac.usac.layout"),
            Self::Unsupported { bit, tool } => {
                let label = match tool {
                    UnsupportedTool::MixedLpd => "mixed_lpd",
                    UnsupportedTool::LpdRate => "lpd_rate",
                    UnsupportedTool::MixedCorePair => "mixed_core_pair",
                    UnsupportedTool::CoreTransition => "core_transition",
                    UnsupportedTool::Fac => "fac",
                    UnsupportedTool::FragmentedPreRoll => "fragmented_pre_roll",
                    UnsupportedTool::ConfigurationChange => "configuration_change",
                    UnsupportedTool::Crossfade => "crossfade",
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
                    if let Some(mode) = pair.stereo_config_index
                        && mode != StereoConfig::Regular
                    {
                        return Err(SynthesisLimit::Mps(mode));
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
    /// parsing. Return only the pre-roll AUs a decoder must synthesize.
    /// Unresolved spectra are not evidence of an unsupported coding tool.
    pub fn synthesis_priming(&self, context: FrameContext<'_>) -> Result<&[Self], SynthesisLimit> {
        if !self.matches_context(context) {
            return Err(SynthesisLimit::Layout);
        }
        context.config.check_synthesis()?;
        let children = match Extension::pre_roll(self.elements.first()) {
            PreRoll::Absent => &[][..],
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
                if roll.apply_crossfade {
                    return Err(SynthesisLimit::Unsupported {
                        bit: roll.bits.start,
                        tool: UnsupportedTool::Crossfade,
                    });
                }
                if context.has_complete_history() {
                    &[]
                } else {
                    roll.access_units.as_slice()
                }
            }
        };
        // Embedded children always begin a fresh run, even when a partial
        // syntax predecessor retains the mode of one or more channels.
        let mut previous = if children.is_empty() {
            context
        } else {
            FrameContext::new(context.config)
        };
        for child in children {
            child.check_tools(previous)?;
            previous = context.with_previous(child);
        }
        self.check_tools(previous)?;
        Ok(children)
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
        let children = self.synthesis_priming(FrameContext::new(config))?;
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
        } else if has_previous {
            None
        } else {
            self.elements.iter().find_map(|element| {
                let FrameElement::Channel { core, .. } = element else {
                    return None;
                };
                core.element.needs_previous().then_some(core.bits.start)
            })
        }
    }

    pub(super) fn check_tools(&self, context: FrameContext<'_>) -> Result<(), SynthesisLimit> {
        for (index, element) in self.elements.iter().enumerate() {
            let FrameElement::Channel { core, sbr, .. } = element else {
                continue;
            };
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
            let check_fd = |channel: Option<&FdChannel>, side| {
                if channel.is_some_and(|fd| fd.fac_data.is_some())
                    && (matches!(&core.element, CoreElement::Lfe(_))
                        || PitchLag::postfilter_limit(context.config).is_none())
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
                    if PitchLag::postfilter_limit(context.config).is_none() {
                        return Err(unsupported(UnsupportedTool::LpdRate));
                    }
                }
                Ok(())
            };
            match &core.element {
                CoreElement::Lfe(channel) => check_fd(Some(channel), Side::First)?,
                CoreElement::Pair {
                    first,
                    second: Some(second),
                } if first.mode() != second.mode() => {
                    // Even a stalled first spectrum leaves both domain bits visible.
                    return Err(unsupported(UnsupportedTool::MixedCorePair));
                }
                CoreElement::Single(ChannelPrefix::FrequencyDomain(fd))
                | CoreElement::Pair {
                    first: ChannelPrefix::FrequencyDomain(fd),
                    ..
                } => {
                    check_fd(Some(&fd.fd_channel_stream), Side::First)?;
                    if let CoreElement::Pair {
                        second: Some(second),
                        ..
                    } = &core.element
                    {
                        // The right mode precedes even a stalled left spectrum.
                        let right = match second {
                            SecondChannel::Stereo(right) => Some(right.as_ref()),
                            SecondChannel::Pending(_) => None,
                            SecondChannel::Separate(_) => return Err(SynthesisLimit::Layout),
                        };
                        check_fd(right, Side::Second)?;
                    }
                }
                _ => {
                    for (side, lpd) in core.element.lpd_channels() {
                        let divisions = lpd.lpd_mode.divisions();
                        let speech = divisions[0] == Division::Acelp;
                        if divisions.iter().any(|&d| (d == Division::Acelp) != speech) {
                            return Err(unsupported(UnsupportedTool::MixedLpd));
                        }
                        let previous = prior.history(side);
                        if let ChannelState::Lpd { last, .. } = previous
                            && (last == Division::Acelp) != speech
                        {
                            return Err(unsupported(UnsupportedTool::MixedLpd));
                        }
                        if PitchLag::postfilter_limit(context.config).is_none() {
                            return Err(unsupported(UnsupportedTool::LpdRate));
                        }
                        // A mixed schedule was rejected above. A leading
                        // LPD correction is visible even when TCX stops
                        // before the first spectrum for lack of a model.
                        if lpd.core_mode_last == CoreMode::LinearPrediction && lpd.fac_data_present
                        {
                            return Err(unsupported(UnsupportedTool::Fac));
                        }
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

    fn lpd_channels(&self) -> impl Iterator<Item = (Side, &LpdPrefix)> {
        let (left, right) = match self {
            Self::Single(ch) => (Some(ch), None),
            Self::Pair {
                first,
                second: Some(SecondChannel::Separate(second)),
            } => (Some(first), Some(second)),
            Self::Pair { first, .. } => (Some(first), None),
            Self::Lfe(_) => (None, None),
        };
        [(Side::First, left), (Side::Second, right)]
            .into_iter()
            .filter_map(|(side, ch)| match ch? {
                ChannelPrefix::LinearPrediction(lpd) => Some((side, lpd.as_ref())),
                ChannelPrefix::FrequencyDomain(_) => None,
            })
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
