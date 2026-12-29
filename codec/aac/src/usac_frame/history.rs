//! Access-unit continuity is checked before looking up a channel.
//! Never substitute the first channel for an unresolved second one.
use super::{
    ChannelPrefix, CoreElement, CoreMode, Division, Element, Extension, FdChannel, SecondChannel,
    SpectralWindow, Spectrum, UsacConfig, UsacFramePrefix, extension::PreRoll,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    First,
    Second,
}

#[derive(Clone, Copy)]
pub(super) enum Previous<'a> {
    Unknown,
    Fd(Option<&'a SpectralWindow>),
    Lpd(Division),
}

impl<'a> Previous<'a> {
    pub(super) fn window(self) -> Option<&'a SpectralWindow> {
        match self {
            Self::Fd(window) => window,
            Self::Unknown | Self::Lpd(_) => None,
        }
    }

    // ISO/IEC 23003-7:2022 §4.3.4.2.1. Missing history alone
    // does not prove a signalled transition is invalid.
    pub(super) fn permits_fac(self) -> bool {
        matches!(self, Self::Unknown | Self::Lpd(Division::Acelp))
    }
}

/// Context for the first core of one access unit. A new
/// configuration, track switch, discontinuity or failure starts cold.
#[derive(Clone, Copy)]
pub struct FrameContext<'a> {
    pub(super) config: &'a UsacConfig,
    previous: Option<&'a CoreElement>,
}

impl<'a> FrameContext<'a> {
    pub fn new(config: &'a UsacConfig) -> Self {
        Self {
            config,
            previous: None,
        }
    }

    /// The caller owns track, configuration and sequence continuity.
    /// Supply only the immediately preceding successful AU. Reject
    /// incompatible element slots, transforms and replacement configs
    /// even if the caller mistakenly carries a frame across a boundary.
    pub fn with_previous(mut self, frame: &'a UsacFramePrefix) -> Self {
        self.previous = frame.compatible_core(self.config);
        self
    }

    pub(super) fn history(self, side: Side) -> Previous<'a> {
        match (self.previous, side) {
            (Some(CoreElement::Single(ch) | CoreElement::Pair { first: ch, .. }), Side::First) => {
                self.channel(ch)
            }
            (Some(CoreElement::Lfe(fd)), Side::First) => self.fd(fd),
            (
                Some(CoreElement::Pair {
                    second: Some(second),
                    ..
                }),
                Side::Second,
            ) => match second {
                SecondChannel::Pending(CoreMode::FrequencyDomain) => Previous::Fd(None),
                SecondChannel::Pending(CoreMode::LinearPrediction) => Previous::Unknown,
                SecondChannel::Stereo(fd) => self.fd(fd),
                SecondChannel::Separate(ch) => self.channel(ch),
            },
            _ => Previous::Unknown,
        }
    }

    fn channel(self, prefix: &'a ChannelPrefix) -> Previous<'a> {
        match prefix {
            ChannelPrefix::FrequencyDomain(fd) => self.fd(&fd.fd_channel_stream),
            ChannelPrefix::LinearPrediction(lpd) => Previous::Lpd(lpd.lpd_mode.divisions()[3]),
        }
    }

    fn fd(self, channel: &'a FdChannel) -> Previous<'a> {
        let Spectrum::Decoded(windows) = &channel.ac_spectral_data.spectrum else {
            return Previous::Fd(None);
        };
        let samples = self.config.frame_length().core_samples() as usize;
        match windows.last() {
            Some(last) if last.lines().checked_mul(windows.len()) == Some(samples) => {
                Previous::Fd(Some(last))
            }
            _ => Previous::Unknown,
        }
    }

    pub(super) fn after_extensions(self, extensions: &'a [Extension]) -> Self {
        match Extension::pre_roll(extensions) {
            PreRoll::Absent => self,
            PreRoll::Fragment => Self::new(self.config),
            PreRoll::Complete(roll) => {
                let active = roll.config.as_ref().map_or(self, |c| Self::new(&c.value));
                roll.access_units
                    .last()
                    .map_or(active, |last| active.with_previous(last))
            }
        }
    }
}

impl UsacFramePrefix {
    fn compatible_core(&self, config: &UsacConfig) -> Option<&CoreElement> {
        if self.core_frame_length != config.frame_length() {
            return None;
        }
        match Extension::pre_roll(&self.extensions) {
            PreRoll::Fragment => return None,
            PreRoll::Complete(roll) if roll.config.as_ref().is_some_and(|c| &c.value != config) => {
                return None;
            }
            _ => {}
        }
        let index = self.extensions.len();
        let (prefix, element) = config.elements().split_at_checked(index)?;
        if !prefix.iter().zip(&self.extensions).all(|(slot, ext)| {
            matches!(slot, Element::Extension(e) if e.usac_ext_element_type == ext.kind)
        }) {
            return None;
        }
        let slot = element.first()?;
        match (slot, &self.core.element) {
            (Element::Single(_), CoreElement::Single(_)) | (Element::Lfe, CoreElement::Lfe(_)) => {
                Some(&self.core.element)
            }
            (Element::Pair(_), CoreElement::Pair { second, .. })
                if (slot.core_channels() == 2) == second.is_some() =>
            {
                Some(&self.core.element)
            }
            _ => None,
        }
    }
}
