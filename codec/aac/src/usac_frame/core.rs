//! Core coder data for one configured slot. AU ordering, extensions and
//! enhancement payloads belong to the enclosing frame reader.
use super::{
    AACCodecError, AACCodecResult, Element, FdChannel, FdPrefix, LpdPrefix,
    history::{CoreContext, Side},
    position,
};
use crate::mpeg4_configuration::usac_specific_config::{CoreConfig, StereoConfig};
use std::ops::Range;
use wire_codec::{BitCursor, InspectLabel, MsbBitCursor, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.core_mode", spec = media_standards::ISO_23003_3_2020, clause = "Table 90")]
#[repr(u8)]
pub enum CoreMode {
    #[inspect(label = "FD")]
    FrequencyDomain = 0,
    #[inspect(label = "LPD")]
    LinearPrediction = 1,
}

impl From<bool> for CoreMode {
    fn from(value: bool) -> Self {
        if value {
            Self::LinearPrediction
        } else {
            Self::FrequencyDomain
        }
    }
}

/// The first channel can be inspected immediately after the mode bits.
/// Locating a second channel's data requires consuming the first one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelPrefix {
    FrequencyDomain(Box<FdPrefix>),
    LinearPrediction(Box<LpdPrefix>),
}

impl ChannelPrefix {
    fn is_complete(&self) -> bool {
        match self {
            Self::FrequencyDomain(fd) => fd.fd_channel_stream.is_complete(),
            Self::LinearPrediction(lpd) => lpd.is_complete(),
        }
    }

    pub fn mode(&self) -> CoreMode {
        match self {
            Self::FrequencyDomain(_) => CoreMode::FrequencyDomain,
            Self::LinearPrediction(_) => CoreMode::LinearPrediction,
        }
    }
}

/// Both mode bits precede the channel data. The second mode is
/// retained even when the first stream cannot be consumed in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecondChannel {
    Pending(CoreMode),
    /// A pair of FD channels shares the stereo tools of the first.
    Stereo(Box<FdChannel>),
    /// At least one LPD stream. Each channel has separate side information.
    Separate(ChannelPrefix),
}

impl SecondChannel {
    pub fn mode(&self) -> CoreMode {
        match self {
            Self::Pending(mode) => *mode,
            Self::Stereo(_) => CoreMode::FrequencyDomain,
            Self::Separate(channel) => channel.mode(),
        }
    }
}

impl CoreElement {
    pub fn is_complete(&self) -> bool {
        match self {
            Self::Single(ch)
            | Self::Pair {
                first: ch,
                second: None,
            } => ch.is_complete(),
            Self::Pair {
                second: Some(second),
                ..
            } => match second {
                SecondChannel::Pending(_) => false,
                SecondChannel::Stereo(fd) => fd.is_complete(),
                SecondChannel::Separate(ch) => ch.is_complete(),
            },
            Self::Lfe(channel) => channel.is_complete(),
        }
    }
}

/// A CPE can signal only one core channel. LFE has no core_mode bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreElement {
    Single(ChannelPrefix),
    Pair {
        first: ChannelPrefix,
        second: Option<SecondChannel>,
    },
    Lfe(Box<FdChannel>),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 27", semantics = "6.2.7")]
#[wire_scope(channel, doc = "Channel in coding order.")]
#[wire_scope(lpd_channel_stream, doc = "Linear prediction channel.")]
#[wire_scope(second_channel, doc = "Second channel after the first coded stream.")]
#[wire_scope(fd_channel_stream, direct_only, spec = media_standards::ISO_23003_3_2020, syntax = "Table 24", semantics = "6.2.6", doc = "Implicit LFE frequency-domain channel.")]
pub struct CorePrefix {
    /// Coding domains and available streams in bitstream order.
    #[wire(rename = "core_mode", values = CoreMode)]
    pub element: CoreElement,
    /// Bit range relative to the original input, also for pre-roll frames.
    #[wire(skip)]
    pub bits: Range<usize>,
}

impl CorePrefix {
    fn mode(b: &mut impl BitCursor, index: u32) -> AACCodecResult<CoreMode> {
        b.scope_indexed(Self::F.channel, index, |b| {
            b.try_map_bit(Self::F.element, |bit| Ok(CoreMode::from(bit)))
        })
    }

    fn channel(
        b: &mut impl MsbBitCursor,
        mode: CoreMode,
        side: Side,
        context: CoreContext<'_>,
        core: CoreConfig,
        stereo: Option<StereoConfig>,
        independent: bool,
    ) -> AACCodecResult<ChannelPrefix> {
        match mode {
            CoreMode::FrequencyDomain => {
                FdPrefix::read(b, context, side, core, stereo, independent)
                    .map(Box::new)
                    .map(ChannelPrefix::FrequencyDomain)
            }
            CoreMode::LinearPrediction => b
                .scope(Self::F.lpd_channel_stream, |b| {
                    LpdPrefix::read(
                        b,
                        context.config.frame_length(),
                        independent,
                        context.history(side),
                    )
                })
                .map(Box::new)
                .map(ChannelPrefix::LinearPrediction),
        }
    }

    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        element: &Element,
        context: CoreContext<'_>,
        independent: bool,
        end: usize,
    ) -> AACCodecResult<Self> {
        let start = position(b, end);
        let element = match element {
            Element::Single(channel) => {
                let mode = Self::mode(b, 0)?;
                CoreElement::Single(Self::channel(
                    b,
                    mode,
                    Side::First,
                    context,
                    channel.usac_core_config,
                    None,
                    independent,
                )?)
            }
            Element::Pair(pair) => {
                let mode = Self::mode(b, 0)?;
                let second = (element.core_channels() == 2)
                    .then(|| Self::mode(b, 1))
                    .transpose()?;
                let stereo = (mode == CoreMode::FrequencyDomain
                    && second == Some(CoreMode::FrequencyDomain))
                .then_some(pair.stereo_config_index.unwrap_or(StereoConfig::Regular));
                let core = pair.channel.usac_core_config;
                let first =
                    Self::channel(b, mode, Side::First, context, core, stereo, independent)?;
                let second = second
                    .map(|mode| {
                        if !first.is_complete() {
                            return Ok(SecondChannel::Pending(mode));
                        }
                        b.scope(Self::F.second_channel, |b| {
                            if let ChannelPrefix::FrequencyDomain(fd) = &first
                                && mode == CoreMode::FrequencyDomain
                            {
                                return fd
                                    .read_right(b, context, core, independent)
                                    .map(Box::new)
                                    .map(SecondChannel::Stereo);
                            }
                            Self::channel(b, mode, Side::Second, context, core, None, independent)
                                .map(SecondChannel::Separate)
                        })
                    })
                    .transpose()?;
                CoreElement::Pair { first, second }
            }
            Element::Lfe => {
                CoreElement::Lfe(Box::new(b.scope(Self::F.fd_channel_stream, |b| {
                    FdChannel::lfe(b, context, independent)
                })?))
            }
            Element::Extension(_) => {
                return Err(AACCodecError::InvalidSyntax("expected USAC core element"));
            }
        };
        Ok(Self {
            element,
            bits: start..position(b, end),
        })
    }
}
