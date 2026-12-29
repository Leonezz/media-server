//! USAC access units delimited by the caller (ISO/IEC 23003-3, 5.3).
//! Element order comes from UsacConfig, not a sync search. Entropy-coded
//! data has no element length, so stop at the first core without guessing
//! where later elements start.
mod avq;
mod extension;
mod fd;
mod history;
mod lpd;
mod pre_roll;
mod spectral;
#[cfg(test)]
mod tests;

use bytes::Buf;
use std::ops::Range;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, InspectLabel, MsbBitCursor, StructSchema, WireCodecError,
    WireDecodeWith, WireInspectWith, WireSchema,
};

pub use crate::transform::{TransformShape, WindowSequence};
use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::usac_specific_config::{
        CoreConfig, Element, FrameLength, StereoConfig, UsacConfig,
    },
};
pub use avq::{AvqIndex, CodebookNumber, FacData};
pub use extension::{Extension, ExtensionData, Fragment, LengthCoding, Payload};
pub use fd::{
    AcSpectralData, CommonWindow, ComplexPrediction, FdChannel, FdPrefix, FdTools, IcsInfo,
    MidSideGroup, NoiseFilling, PredictionDelta, PredictionDirection, PredictionUsage,
    ScaleFactorGroup, ScaleFactors, StereoMask, StereoTns, StereoTools, TimeWarp, TnsCoefficients,
    TnsData, TnsFilter, TnsPlacement, TnsWindow,
};
pub use history::FrameContext;
use history::Side;
pub use lpd::{
    AcelpCoreMode, AcelpFrame, AcelpSubframe, Division, FdTransition, LpcFilter, LpcMode, LpcSet,
    LpdBlock, LpdCoding, LpdMode, LpdPrefix, LpdTail, PitchIndex, TcxHeader,
};
pub use pre_roll::{AudioPreRoll, EmbeddedConfig};
pub use spectral::{SpectralPair, SpectralWindow, Spectrum};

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
    fn is_complete(&self) -> bool {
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
#[wire_opaque(
    coded_data,
    doc = "Remaining core syntax and subsequent elements in this access unit."
)]
pub struct CorePrefix {
    /// Coding domains and available streams in bitstream order.
    #[wire(rename = "core_mode", values = CoreMode)]
    pub element: CoreElement,
    /// Bit range relative to the original input, also for pre-roll frames.
    #[wire(skip)]
    pub coded_data: Range<usize>,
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
        context: FrameContext<'_>,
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

    fn read(
        b: &mut impl MsbBitCursor,
        element: &Element,
        has_following: bool,
        context: FrameContext<'_>,
        independent: bool,
        end: usize,
    ) -> AACCodecResult<Self> {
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
                let stereo = (second == Some(CoreMode::FrequencyDomain))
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
        let start = position(b, end);
        // A complete final core stream can end exactly at the AU boundary.
        // Missing history, later configured elements or enhancement data
        // still need a nonempty suffix.
        let following = has_following
            || (!matches!(element, CoreElement::Lfe(_)) && context.config.frame_length().has_sbr());
        if start != end || following || !element.is_complete() {
            b.bit_range(Self::F.coded_data, (end - start).max(1) as u32)?;
        }
        Ok(Self {
            element,
            coded_data: start..end,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Current,
    PreRoll,
}

/// A bounded access unit through the first core's known prefix. Ranges
/// throughout the tree are measured in bits from the outer AU's first bit.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "usac_frame", spec = media_standards::ISO_23003_3_2020, syntax = "Table 21", semantics = "6.2.2")]
#[wire_scope(bits, local, doc = "One bounded USAC access unit.")]
pub struct UsacFramePrefix {
    /// Complete access unit including its unresolved suffix.
    #[wire(skip)]
    pub bits: Range<usize>,
    /// The frame can be decoded independently of preceding frames.
    pub usac_independency_flag: bool,
    /// Configured extensions preceding the first core, including absent ones.
    pub extensions: Vec<Extension>,
    /// Active configuration after any in-band pre-roll change.
    #[wire(skip)]
    core_frame_length: FrameLength,
    /// First single, pair or LFE element.
    pub core: CorePrefix,
}

fn position(b: &impl MsbBitCursor, end: usize) -> usize {
    end - b.available_bits_up_to(end)
}

impl UsacFramePrefix {
    fn read(
        b: &mut impl MsbBitCursor,
        context: FrameContext<'_>,
        bits: Range<usize>,
        placement: Placement,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let usac_independency_flag = b.bit(f.usac_independency_flag)?;
        let mut extensions = Vec::new();
        let (core, core_frame_length) = loop {
            // A leading AudioPreRoll can switch configurations. Apply it
            // locally to this AU without mutating the caller's description.
            let active = context.after_extensions(&extensions);
            let index = extensions.len();
            let Some(element) = active.config.elements().get(index) else {
                return Err(AACCodecError::InvalidSyntax("missing USAC core element"));
            };
            let Element::Extension(ext) = element else {
                let core = b.scope(f.core, |b| {
                    CorePrefix::read(
                        b,
                        element,
                        index + 1 < active.config.elements().len(),
                        active,
                        usac_independency_flag,
                        bits.end,
                    )
                })?;
                break (core, active.config.frame_length());
            };
            let value = b.scope_indexed(f.extensions, index as u32, |b| {
                Extension::read(b, ext, active.config, bits.end, placement, index)
            })?;
            extensions.push(value);
        };
        Ok(Self {
            bits,
            usac_independency_flag,
            extensions,
            core_frame_length,
            core,
        })
    }
}

impl WireInspectWith<FrameContext<'_>> for UsacFramePrefix {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        context: FrameContext<'_>,
    ) -> AACCodecResult<Self> {
        let len = c.remaining();
        // Wire bit lengths and effective spans are u32.
        let max = (u32::MAX / 8) as usize;
        if len > max {
            return Err(WireCodecError::LengthOverflow { value: len, max }.into());
        }
        c.msb_bits(Self::F.bits, len, |b| {
            Self::read(b, context, 0..len * 8, Placement::Current)
        })
    }
}

impl WireDecodeWith<FrameContext<'_>> for UsacFramePrefix {
    type Error = AACCodecError;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        context: FrameContext<'_>,
    ) -> AACCodecResult<Self> {
        Self::decode_wire_with(c, context)
    }
}
