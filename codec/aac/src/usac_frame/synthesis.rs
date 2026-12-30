//! Configuration and per-access-unit limits of the native FD synthesis
//! path. Syntax inspection can use these without linking the filterbank.
use super::{
    ChannelPrefix, CoreElement, CoreMode, EnvelopeData, Extension, FdChannel, FrameContext,
    FrameElement, FrameEnd, InterTesMode, Patching, PvcMode, SbrChannels, SbrPrefix, SecondChannel,
    UsacConfig, UsacFrame, extension::PreRoll,
};
use crate::mpeg4_configuration::usac_specific_config::{
    Element, ExtensionType, FrameLength, StereoConfig,
};
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum UnsupportedTool {
    #[error("linear prediction domain coding")]
    Lpd,
    #[error("forward aliasing cancellation")]
    Fac,
    #[error("fragmented audio pre-roll")]
    FragmentedPreRoll,
    #[error("pre-roll configuration change")]
    ConfigurationChange,
    #[error("pre-roll crossfade")]
    Crossfade,
    #[error("predictive vector coding")]
    Pvc,
    #[error("harmonic SBR transposition")]
    HarmonicSbr,
    #[error("SBR pre-processing")]
    SbrPreprocessing,
    #[error("inter-frame temporal envelope shaping")]
    InterTes,
}

/// A recognized coding choice. Damaged data and missing references are
/// decode failures, never a reason to disable an otherwise usable track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SynthesisLimit {
    #[error("USAC eSBR synthesis unavailable for {0:?}")]
    Sbr(FrameLength),
    #[error("USAC stereo synthesis unavailable for {0:?}")]
    Mps(StereoConfig),
    #[error("USAC SBR with LFE is unsupported")]
    SbrLfe,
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
            Self::Sbr(frame) => reason!("aac.usac.sbr", index = u8::from(frame)),
            Self::Mps(mode) => reason!("aac.usac.mps", index = u8::from(mode)),
            Self::SbrLfe => reason!("aac.usac.sbr_lfe"),
            Self::TimeWarp => reason!("aac.usac.time_warp"),
            Self::Extension(kind) => reason!("aac.usac.extension", kind = u32::from(kind)),
            Self::Layout => reason!("aac.usac.layout"),
            Self::Unsupported { bit, tool } => {
                let label = match tool {
                    UnsupportedTool::Lpd => "lpd",
                    UnsupportedTool::Fac => "fac",
                    UnsupportedTool::FragmentedPreRoll => "fragmented_pre_roll",
                    UnsupportedTool::ConfigurationChange => "configuration_change",
                    UnsupportedTool::Crossfade => "crossfade",
                    UnsupportedTool::Pvc => "pvc",
                    UnsupportedTool::HarmonicSbr => "harmonic_sbr",
                    UnsupportedTool::SbrPreprocessing => "sbr_preprocessing",
                    UnsupportedTool::InterTes => "inter_tes",
                };
                reason!("aac.usac.unsupported_tool", bit, tool = label)
            }
        })
    }
}

impl UsacConfig {
    /// Configuration-only gate. The core domain and transitions can still
    /// change per access unit, even for an unchanged sample description.
    pub fn check_fd_synthesis(&self) -> Result<(), SynthesisLimit> {
        if matches!(
            self.frame_length(),
            FrameLength::Sbr8To3 | FrameLength::Sbr4To1
        ) {
            return Err(SynthesisLimit::Sbr(self.frame_length()));
        }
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
                Element::Lfe if self.frame_length().has_sbr() => {
                    return Err(SynthesisLimit::SbrLfe);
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

/// How an FD decoder can enter an access unit. Tool support is reported
/// separately because a dependent AU may still be valid in sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdEntry {
    /// Requires a continuous predecessor.
    Dependent,
    /// Can start with a new binding's initial filterbank state.
    Initial,
    /// Includes an independent pre-roll usable after interrupted playback.
    PreRoll,
}

impl SbrPrefix {
    // Configuration enables optional tools. Only the AU selects
    // harmonic transposition, preprocessing, PVC mode and temporal shaping.
    fn unsupported_tool(&self) -> Option<UnsupportedTool> {
        let info = self.update.parameters().map(|p| p.info);
        if info.is_some_and(|i| matches!(i.bs_pvc_mode, Some(PvcMode::Mode1 | PvcMode::Mode2))) {
            return Some(UnsupportedTool::Pvc);
        }
        if matches!(
            self.channels,
            SbrChannels::Single(Patching::Harmonic(_))
                | SbrChannels::Coupled(Patching::Harmonic(_))
                | SbrChannels::Separate([Patching::Harmonic(_), _] | [_, Patching::Harmonic(_)])
        ) {
            return Some(UnsupportedTool::HarmonicSbr);
        }
        if info.is_some_and(|i| i.bs_sbr_preprocessing) {
            return Some(UnsupportedTool::SbrPreprocessing);
        }
        let shaped = self.spectrum()?.payload.envelopes.iter().any(|data| {
            matches!(data, EnvelopeData::Bands(rows) if rows.iter().any(|row| {
                row.bs_inter_temp_shape_mode.is_some_and(|mode| mode != InterTesMode::Gamma0)
            }))
        });
        shaped.then_some(UnsupportedTool::InterTes)
    }
}

impl UsacFrame {
    /// Check the visible coding tools against the same context used for
    /// parsing. Return only the pre-roll AUs a decoder must synthesize.
    /// Unresolved spectra are not evidence of an unsupported coding tool.
    pub fn fd_priming(&self, context: FrameContext<'_>) -> Result<&[Self], SynthesisLimit> {
        if !self.matches_context(context) {
            return Err(SynthesisLimit::Layout);
        }
        context.config.check_fd_synthesis()?;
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
        for child in children {
            child.check_fd_tools()?;
        }
        self.check_fd_tools()?;
        Ok(children)
    }

    /// Check the same cold transform sequence as the PCM decoder. An
    /// independent AU resets entropy, but only real pre-roll can restore
    /// the overlap lost when a continuous run is interrupted.
    pub fn fd_entry(&self, config: &UsacConfig) -> Result<FdEntry, SynthesisLimit> {
        let children = self.fd_priming(FrameContext::new(config))?;
        for (index, frame) in children.iter().chain(std::iter::once(self)).enumerate() {
            if frame.missing_fd_history(index != 0).is_some() {
                return Ok(FdEntry::Dependent);
            }
        }
        if self.usac_independency_flag && !children.is_empty() {
            Ok(FdEntry::PreRoll)
        } else {
            Ok(FdEntry::Initial)
        }
    }

    pub(crate) fn missing_fd_history(&self, has_previous: bool) -> Option<usize> {
        if !self.usac_independency_flag && !has_previous {
            Some(self.bits.start)
        } else if self.end != FrameEnd::Aligned {
            Some(self.tail().start)
        } else {
            None
        }
    }

    fn check_fd_tools(&self) -> Result<(), SynthesisLimit> {
        for element in &self.elements {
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
            let check = |channel: &FdChannel| {
                if channel.fac_data.is_some() {
                    return Err(SynthesisLimit::Unsupported {
                        bit,
                        tool: UnsupportedTool::Fac,
                    });
                }
                Ok(())
            };
            let (first, second) = match &core.element {
                CoreElement::Lfe(channel) => {
                    check(channel)?;
                    continue;
                }
                CoreElement::Single(channel) => (channel, None),
                CoreElement::Pair { first, second } => (first, second.as_ref()),
            };
            let lpd = SynthesisLimit::Unsupported {
                bit,
                tool: UnsupportedTool::Lpd,
            };
            let ChannelPrefix::FrequencyDomain(fd) = first else {
                return Err(lpd);
            };
            // Both modes precede the first spectrum. Even a reader stalled
            // on the left spectrum can identify a pending right LPD mode.
            if second.is_some_and(|s| s.mode() == CoreMode::LinearPrediction) {
                return Err(lpd);
            }
            check(&fd.fd_channel_stream)?;
            if let Some(SecondChannel::Stereo(channel)) = second {
                check(channel)?;
            }
        }
        Ok(())
    }
}
