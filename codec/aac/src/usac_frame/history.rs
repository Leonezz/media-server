//! Access-unit continuity is checked before looking up a channel.
//! Never substitute the first channel for an unresolved second one.
mod saved;
use super::mps::MpsHistory;
use super::sbr::SbrHistory;
pub use saved::{SyntaxHistory, SynthesisHistory};

use super::{
    AACCodecError, AACCodecResult, ChannelPrefix, ChannelSlot, CoreElement, CoreMode, Division,
    Element, Extension, FdChannel, FdTools, FrameElement, FrameEnd, IcsInfo, LpcFilter,
    SecondChannel, Spectrum, UsacConfig, UsacFrame, extension::PreRoll, spectral::Model,
};

use crate::mpeg4_configuration::usac_specific_config::{
    Channel, ChannelPair, ExtensionType, FrameLength, Layout,
};
use std::{num::NonZeroU32, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    First,
    Second,
}

/// Parsed and retained channels use the same mode and window rules.
/// Arithmetic models and terminal LPC parameters can be borrowed or owned.
#[derive(Clone, Copy)]
pub(super) enum ChannelState<M, L> {
    Unknown,
    /// Both mode bits precede the streams, even if the first one stalled.
    Pending(CoreMode),
    Fd {
        info: IcsInfo,
        window: Option<M>,
    },
    Lpd {
        last: Division,
        window: Option<M>,
        lpc4: Option<L>,
    },
}

pub(super) type Previous<'a> = ChannelState<Model<'a>, &'a LpcFilter>;

impl<'a> Previous<'a> {
    pub(super) fn window(self) -> Option<Model<'a>> {
        match self {
            Self::Fd { window, .. } | Self::Lpd { window, .. } => window,
            Self::Unknown | Self::Pending(_) => None,
        }
    }

    pub(super) fn lpc4(self) -> Option<&'a LpcFilter> {
        match self {
            Self::Lpd { lpc4, .. } => lpc4,
            _ => None,
        }
    }

    pub(super) fn mode(self) -> Option<CoreMode> {
        match self {
            Self::Fd { .. } => Some(CoreMode::FrequencyDomain),
            Self::Pending(mode) => Some(mode),
            Self::Lpd { .. } => Some(CoreMode::LinearPrediction),
            Self::Unknown => None,
        }
    }

    pub(super) fn short_window(self) -> Option<bool> {
        match self {
            Self::Fd { info, .. } => Some(info.is_short()),
            _ => None,
        }
    }

    // ISO/IEC 23003-7:2022 §4.3.4.2.8. Both mode bits precede
    // the spectra, so a stalled second channel can still rule out MDST.
    pub(super) fn check_mdst_reference(self, current: IcsInfo) -> AACCodecResult<()> {
        if self.mode() == Some(CoreMode::LinearPrediction) {
            return Err(AACCodecError::InvalidSyntax(
                "USAC use_prev_frame after linear prediction",
            ));
        }
        if self
            .short_window()
            .is_some_and(|short| short != current.is_short())
        {
            return Err(AACCodecError::InvalidSyntax(
                "USAC use_prev_frame across a transform length change",
            ));
        }
        Ok(())
    }

    // ISO/IEC 23003-7:2022 §4.3.4.2.1. Missing history alone
    // does not prove a signalled transition is invalid.
    pub(super) fn permits_fac(self) -> bool {
        match self {
            Self::Unknown | Self::Pending(CoreMode::LinearPrediction) => true,
            Self::Lpd { last, .. } => last == Division::Acelp,
            Self::Fd { .. } | Self::Pending(CoreMode::FrequencyDomain) => false,
        }
    }
}

/// The full decoder layout remains known even when the element walk
/// stops early. Keep the bounded channel settings and extension framing,
/// never the extension payloads or a chain of previous frames.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct FrameLayout {
    frame_length: FrameLength,
    output_rate: u32,
    speakers: Layout,
    slots: Box<[Slot]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Single(Channel),
    Pair(ChannelPair),
    Lfe,
    Extension {
        kind: ExtensionType,
        default_length: Option<NonZeroU32>,
        fragmented: bool,
    },
}

impl From<&Element> for Slot {
    fn from(element: &Element) -> Self {
        match element {
            Element::Single(c) => Self::Single(*c),
            Element::Pair(c) => Self::Pair(*c),
            Element::Lfe => Self::Lfe,
            Element::Extension(e) => Self::Extension {
                kind: e.usac_ext_element_type,
                default_length: e.usac_ext_element_default_length,
                fragmented: e.usac_ext_element_payload_frag,
            },
        }
    }
}

impl FrameLayout {
    fn matches(&self, config: &UsacConfig) -> bool {
        self.frame_length == config.frame_length()
            && self.output_rate == config.frequency().hz()
            && &self.speakers == config.layout()
            && self
                .slots
                .iter()
                .copied()
                .eq(config.elements().iter().map(Slot::from))
    }
}

#[derive(Clone, Copy)]
enum Reference<'a> {
    Parsed(&'a UsacFrame),
    Saved(&'a SyntaxHistory),
}

impl Reference<'_> {
    fn complete(self) -> bool {
        match self {
            Self::Parsed(frame) => frame.end == FrameEnd::Aligned,
            Self::Saved(history) => history.end == FrameEnd::Aligned,
        }
    }
}

/// The caller owns track, configuration and sequence continuity. Only
/// supply the immediately preceding successful AU. Discontinuities start cold.
#[derive(Clone, Copy)]
pub struct FrameContext<'a> {
    pub(super) config: &'a UsacConfig,
    previous: Option<Reference<'a>>,
}

impl<'a> FrameContext<'a> {
    pub fn new(config: &'a UsacConfig) -> Self {
        Self {
            config,
            previous: None,
        }
    }

    /// Never use the history of a displaced channel or a different transform.
    pub fn with_previous(mut self, frame: &'a UsacFrame) -> Self {
        self.previous = frame
            .compatible_with(self.config)
            .then_some(Reference::Parsed(frame));
        self
    }

    /// Restore syntax independently of PCM eligibility. The caller owns
    /// stream continuity and the complete slot layout must still match.
    pub fn with_history(mut self, history: &'a SyntaxHistory) -> Self {
        self.previous = history
            .layout
            .matches(self.config)
            .then_some(Reference::Saved(history));
        self
    }

    /// Use the last committed channel models only for the same slot layout.
    pub fn with_synthesis_history(self, history: &'a SynthesisHistory) -> Self {
        self.with_history(&history.0)
    }

    pub(super) fn has_complete_history(self) -> bool {
        self.previous.is_some_and(Reference::complete)
    }

    pub(super) fn replaces_config(self, first: Option<&FrameElement>) -> bool {
        matches!(Extension::pre_roll(first), PreRoll::Complete(roll)
            if roll.replacement_for(self.config).is_some())
    }

    pub(super) fn after_first(self, first: Option<&'a FrameElement>) -> Self {
        match Extension::pre_roll(first) {
            PreRoll::Absent => self,
            PreRoll::Fragment => Self::new(self.config),
            PreRoll::Complete(roll) => {
                // With an uninterrupted stream and unchanged configuration,
                // the embedded children prime random access only (§7.18).
                // They are still parsed on their own cold history.
                // A crossfade request only acts on a decoder transition.
                let active = match roll.replacement_for(self.config) {
                    Some(config) => Self::new(&config.value),
                    None if self.has_complete_history() => return self,
                    // Without a child the known predecessor mode still
                    // constrains FAC, even if its spectrum was incomplete.
                    None => self,
                };
                // Children have already been parsed with this configuration.
                // A child cannot carry a second, recursive pre-roll.
                match roll.access_units.last() {
                    Some(last) => Self {
                        config: active.config,
                        previous: Some(Reference::Parsed(last)),
                    },
                    None => active,
                }
            }
        }
    }

    pub(super) fn layout(self) -> Arc<FrameLayout> {
        if let Some(previous) = self.previous {
            return Arc::clone(match previous {
                Reference::Parsed(frame) => &frame.layout,
                Reference::Saved(history) => &history.layout,
            });
        }
        Arc::new(FrameLayout {
            frame_length: self.config.frame_length(),
            output_rate: self.config.frequency().hz(),
            speakers: self.config.layout().clone(),
            slots: self.config.elements().iter().map(Slot::from).collect(),
        })
    }

    pub(super) fn sbr(self, index: usize) -> Option<SbrHistory> {
        match self.previous? {
            Reference::Saved(history) => history.slots.get(index)?.sbr.as_deref().cloned(),
            Reference::Parsed(frame) => match frame.elements.get(index)? {
                FrameElement::Channel { sbr: Some(sbr), .. } => Some(sbr.history()),
                _ => None,
            },
        }
    }

    pub(super) fn mps(self, index: usize) -> Option<MpsHistory> {
        match self.previous? {
            Reference::Saved(history) => history.slots.get(index)?.mps.as_deref().cloned(),
            Reference::Parsed(frame) => match (
                frame.elements.get(index)?,
                self.config.elements().get(index)?,
            ) {
                (
                    FrameElement::Channel {
                        mps: Some(data), ..
                    },
                    Element::Pair(pair),
                ) => data.history(pair.mps212_config.as_ref()?),
                _ => None,
            },
        }
    }

    pub(super) fn core(self, index: usize) -> CoreContext<'a> {
        let previous = match self.previous {
            Some(Reference::Saved(history)) => history.slots.get(index).map(CoreReference::Saved),
            Some(Reference::Parsed(frame)) => match frame.elements.get(index) {
                Some(FrameElement::Channel { core, .. }) => {
                    Some(CoreReference::Parsed(&core.element))
                }
                _ => None,
            },
            None => None,
        };
        CoreContext {
            config: self.config,
            previous,
        }
    }
}

#[derive(Clone, Copy)]
enum CoreReference<'a> {
    Parsed(&'a CoreElement),
    Saved(&'a saved::SavedSlot),
}

/// Slot selection is complete before inspecting either channel.
#[derive(Clone, Copy)]
pub(super) struct CoreContext<'a> {
    pub(super) config: &'a UsacConfig,
    previous: Option<CoreReference<'a>>,
}
impl<'a> CoreContext<'a> {
    pub(super) fn history(self, side: Side) -> Previous<'a> {
        let previous = match self.previous {
            Some(CoreReference::Saved(slot)) => return slot.history(side),
            Some(CoreReference::Parsed(core)) => core,
            None => return Previous::Unknown,
        };
        match (previous, side) {
            (CoreElement::Single(ch) | CoreElement::Pair { first: ch, .. }, Side::First) => {
                self.channel(ch)
            }
            (CoreElement::Lfe(fd), Side::First) => self.fd(fd, None),
            (
                CoreElement::Pair {
                    first,
                    second: Some(second),
                },
                Side::Second,
            ) => match second {
                SecondChannel::Pending(mode) => match first.shared_ics() {
                    Some(info) => Previous::Fd { info, window: None },
                    None => Previous::Pending(*mode),
                },
                SecondChannel::Stereo(fd) => self.fd(fd, first.shared_ics()),
                SecondChannel::Separate(ch) => self.channel(ch),
            },
            _ => Previous::Unknown,
        }
    }

    fn channel(self, prefix: &'a ChannelPrefix) -> Previous<'a> {
        match prefix {
            ChannelPrefix::FrequencyDomain(fd) => {
                self.fd(&fd.fd_channel_stream, prefix.shared_ics())
            }
            ChannelPrefix::LinearPrediction(lpd) => Previous::Lpd {
                last: lpd.lpd_mode.divisions()[3],
                window: lpd.last_model(),
                lpc4: lpd.terminal_lpc(),
            },
        }
    }

    fn fd(self, channel: &'a FdChannel, shared: Option<IcsInfo>) -> Previous<'a> {
        // The window sequence is known before the first arithmetic symbol.
        // A cold read can still validate the next short_fac_flag.
        let Some(info) = shared.or(channel.ics_info) else {
            return Previous::Pending(CoreMode::FrequencyDomain);
        };
        let Spectrum::Decoded(windows) = &channel.ac_spectral_data.spectrum else {
            return Previous::Fd { info, window: None };
        };
        let samples = self.config.frame_length().core_samples() as usize;
        match windows.last() {
            Some(last) if last.lines().checked_mul(windows.len()) == Some(samples) => {
                Previous::Fd {
                    info,
                    window: Some(Model::Window(last)),
                }
            }
            _ => Previous::Unknown,
        }
    }
}

impl ChannelPrefix {
    fn shared_ics(&self) -> Option<IcsInfo> {
        if let Self::FrequencyDomain(fd) = self
            && let FdTools::Stereo(stereo) = &fd.tools
        {
            return stereo.window.as_ref().map(|w| w.ics_info);
        }
        None
    }
}

impl FrameElement {
    fn matches_slot(&self, slot: &Element) -> bool {
        let (core, sbr, mps) = match self {
            Self::Extension(ext) => {
                return matches!(slot, Element::Extension(e)
                if e.usac_ext_element_type == ext.kind);
            }
            Self::Channel { core, sbr, mps } => (core, sbr, mps),
        };
        if !core.element.tools_match_modes() {
            return false;
        }
        let channel = match (slot, &core.element) {
            (Element::Single(ch), CoreElement::Single(_)) => ChannelSlot::Single(ch),
            (Element::Lfe, CoreElement::Lfe(_)) => ChannelSlot::Lfe,
            (Element::Pair(pair), CoreElement::Pair { second, .. })
                if (slot.core_channels() == 2) == second.is_some() =>
            {
                ChannelSlot::Pair(pair)
            }
            _ => return false,
        };
        let expected = if core.element.is_complete() {
            channel.sbr()
        } else {
            None
        };
        sbr.as_ref().map(|p| p.slot) == expected
            && channel.mps(sbr.as_deref()).is_some() == mps.is_some()
    }
}

impl UsacFrame {
    // The leading pre-roll slot belongs to the input configuration even
    // when its payload replaces the layout for the rest of this AU.
    pub(super) fn matches_context(&self, context: FrameContext<'_>) -> bool {
        let first = self.elements.first();
        match (&self.replaced_layout, context.replaces_config(first)) {
            (None, false) => {}
            (Some(input), true) if input.matches(context.config) => {}
            _ => return false,
        }
        first
            .zip(context.config.elements().first())
            .is_some_and(|(entry, slot)| entry.matches_slot(slot))
            && self.matches_layout(context.after_first(first).config)
    }

    fn compatible_with(&self, config: &UsacConfig) -> bool {
        match Extension::pre_roll(self.elements.first()) {
            PreRoll::Fragment => false,
            PreRoll::Complete(roll) if roll.replacement_for(config).is_some() => false,
            _ => self.matches_layout(config),
        }
    }

    fn matches_layout(&self, config: &UsacConfig) -> bool {
        if !self.layout.matches(config) {
            return false;
        }
        // Frame elements are public. Verify the supplied prefix also
        // agrees with the private binding before indexing it.
        let slots = config.elements();
        if self.elements.len() > slots.len()
            || (self.end == FrameEnd::Aligned && self.elements.len() != slots.len())
        {
            return false;
        }
        slots
            .iter()
            .zip(&self.elements)
            .all(|(slot, entry)| entry.matches_slot(slot))
    }
}
