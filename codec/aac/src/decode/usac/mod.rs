//! Native USAC frequency-domain synthesis (ISO/IEC 23003-3:2020).
//!
//! A decoder owns one continuous stream. Output is unclipped, interleaved
//! in configured element order, before loudness normalization, edit lists
//! or container trimming. One outer access unit yields one core frame.
mod spectrum;

use super::filterbank::{self, Windowing};
use crate::{
    errors::AACCodecError,
    mpeg4_configuration::usac_specific_config::{Element, ExtensionType, FrameLength, UsacConfig},
    usac_frame::{
        BandTable, ChannelPrefix, CoreElement, Extension, FdTools, FrameContext, FrameElement,
        FrameEnd, IcsInfo, PreRoll, SecondChannel, Side, UsacFrame, WindowSequence,
    },
};
use bytes::Bytes;
use spectrum::{Channel, Noise};
use thiserror::Error;
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum Tool {
    #[error("linear prediction domain coding")]
    Lpd,
    #[error("forward aliasing cancellation")]
    Fac,
    #[error("complex stereo prediction")]
    ComplexPrediction,
    #[error("fragmented audio pre-roll")]
    FragmentedPreRoll,
    #[error("pre-roll configuration change")]
    ConfigurationChange,
    #[error("pre-roll crossfade")]
    Crossfade,
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("USAC syntax: {0}")]
    Syntax(#[from] AACCodecError),
    #[error("USAC eSBR synthesis unavailable for {0:?}")]
    Sbr(FrameLength),
    #[error("USAC time-warped MDCT is unsupported")]
    TimeWarp,
    #[error("USAC extension {0:?} is unsupported")]
    Extension(ExtensionType),
    #[error("USAC output layout is incomplete")]
    Layout,
    #[error("USAC element at bit {bit} requires {tool}")]
    Unsupported { bit: usize, tool: Tool },
    #[error("USAC requires previous frame at bit {bit}")]
    MissingHistory { bit: usize },
    #[error("USAC channel {channel} produced a non-finite signal")]
    NonFinite { channel: usize },
}

impl Diagnostic for DecodeError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Syntax(ref e) => return e.diagnostic(),
            Self::Sbr(frame) => reason!("aac.usac.sbr", index = u8::from(frame)),
            Self::TimeWarp => reason!("aac.usac.time_warp"),
            Self::Extension(kind) => reason!("aac.usac.extension", kind = u32::from(kind)),
            Self::Layout => reason!("aac.usac.layout"),
            Self::Unsupported { bit, .. } => reason!("aac.usac.unsupported_tool", bit),
            Self::MissingHistory { bit } => reason!("aac.usac.missing_history", bit),
            Self::NonFinite { channel } => reason!("aac.usac.non_finite", channel),
        })
    }
}

pub struct Decoder {
    config: UsacConfig,
    history: Option<History>,
}

struct History {
    frame: UsacFrame,
    channels: Vec<Overlap>,
}

struct Overlap {
    info: IcsInfo,
    noise: Noise,
    tail: Vec<f32>,
}

impl Decoder {
    pub fn try_new(config: &UsacConfig) -> Result<Self, DecodeError> {
        if config.frame_length().has_sbr() {
            return Err(DecodeError::Sbr(config.frame_length()));
        }
        for element in config.elements() {
            let core = match element {
                Element::Single(ch) => ch.usac_core_config,
                Element::Pair(pair) => pair.channel.usac_core_config,
                Element::Lfe => continue,
                Element::Extension(ext) => match ext.usac_ext_element_type {
                    ExtensionType::Fill | ExtensionType::AudioPreRoll => continue,
                    kind => return Err(DecodeError::Extension(kind)),
                },
            };
            if core.tw_mdct {
                return Err(DecodeError::TimeWarp);
            }
        }
        if config.output_channels().is_none() {
            return Err(DecodeError::Layout);
        }
        Ok(Self {
            config: config.clone(),
            history: None,
        })
    }

    pub fn config(&self) -> &UsacConfig {
        &self.config
    }

    /// Drop arithmetic, overlap and noise history together on a discontinuity.
    pub fn reset(&mut self) {
        self.history = None;
    }

    /// Independent frames still overlap the previous
    /// transform in a continuous run. Only cold starts consume embedded
    /// pre-roll for an unchanged configuration (§§4.4.1 and 7.18).
    pub fn decode_pcm(&mut self, bytes: Bytes) -> Result<Vec<f32>, DecodeError> {
        let ctx = FrameContext::new(&self.config);
        let ctx = self
            .history
            .as_ref()
            .map_or(ctx, |h| ctx.with_previous(&h.frame));
        let frame = UsacFrame::decode_with_exact(bytes, ctx)?;
        let previous = self
            .history
            .as_ref()
            .map_or(&[][..], |h| h.channels.as_slice());
        let mut primed = Vec::new();
        let previous = match Extension::pre_roll(frame.elements.first()) {
            PreRoll::Absent => previous,
            PreRoll::Fragment => {
                return Err(DecodeError::Unsupported {
                    bit: frame.elements[0].bits().start,
                    tool: Tool::FragmentedPreRoll,
                });
            }
            PreRoll::Complete(roll) => {
                if let Some(config) = &roll.config
                    && config.value != self.config
                {
                    return Err(DecodeError::Unsupported {
                        bit: config.bits.start,
                        tool: Tool::ConfigurationChange,
                    });
                }
                if roll.apply_crossfade {
                    return Err(DecodeError::Unsupported {
                        bit: roll.bits.start,
                        tool: Tool::Crossfade,
                    });
                }
                if previous.is_empty() {
                    for child in &roll.access_units {
                        primed = self.synthesize(child, &primed)?.channels;
                    }
                    &primed
                } else {
                    previous
                }
            }
        };
        let output = self.synthesize(&frame, previous)?;
        // Publish both syntax and synthesis state only after the last
        // channel and every contributing child have succeeded.
        self.history = Some(History {
            frame,
            channels: output.channels,
        });
        Ok(output.pcm)
    }

    fn synthesize(&self, frame: &UsacFrame, previous: &[Overlap]) -> Result<Output, DecodeError> {
        if !frame.usac_independency_flag && previous.is_empty() {
            return Err(DecodeError::MissingHistory {
                bit: frame.bits.start,
            });
        }
        if frame.end != FrameEnd::Aligned {
            return Err(DecodeError::MissingHistory {
                bit: frame.tail().start,
            });
        }
        let table = BandTable::new(&self.config);
        let count = self.config.core_channels();
        let mut output = Output {
            channels: Vec::with_capacity(count),
            pcm: vec![0.; count * table.core_samples()],
        };
        for element in &frame.elements {
            let FrameElement::Channel { core, .. } = element else {
                continue;
            };
            let bit = core.bits.start;
            let index = output.channels.len();
            let left = previous.get(index);
            let single = match &core.element {
                CoreElement::Lfe(channel) => channel.as_ref(),
                CoreElement::Single(ChannelPrefix::FrequencyDomain(fd)) => &fd.fd_channel_stream,
                CoreElement::Pair {
                    first: ChannelPrefix::FrequencyDomain(fd),
                    second: Some(SecondChannel::Stereo(second)),
                } => {
                    let FdTools::Stereo(tools) = &fd.tools else {
                        return Err(DecodeError::Layout);
                    };
                    let right = previous.get(index + 1);
                    let mut a = Channel::new(
                        table,
                        &fd.fd_channel_stream,
                        Some(tools),
                        Side::First,
                        left.map(|p| p.noise),
                        bit,
                    )?;
                    let mut b = Channel::new(
                        table,
                        second,
                        Some(tools),
                        Side::Second,
                        right.map(|p| p.noise),
                        bit,
                    )?;
                    a.stereo(&mut b, tools, bit)?;
                    output.push(a, left, count)?;
                    output.push(b, right, count)?;
                    continue;
                }
                _ => {
                    return Err(DecodeError::Unsupported {
                        bit,
                        tool: Tool::Lpd,
                    });
                }
            };
            let mut channel =
                Channel::new(table, single, None, Side::First, left.map(|p| p.noise), bit)?;
            channel.filter();
            output.push(channel, left, count)?;
        }
        if output.channels.len() != count {
            return Err(DecodeError::Layout);
        }
        Ok(output)
    }
}

struct Output {
    channels: Vec<Overlap>,
    pcm: Vec<f32>,
}

impl Output {
    fn push(
        &mut self,
        channel: Channel<'_>,
        previous: Option<&Overlap>,
        count: usize,
    ) -> Result<(), DecodeError> {
        let info = channel.info;
        // §7.9.3.2 uses the same shape on both halves at startup.
        let shape = previous
            .map_or(info.window_shape, |p| p.info.window_shape)
            .into();
        let windowing = match (
            previous.map(|p| p.info.window_sequence),
            info.window_sequence,
        ) {
            (
                Some(WindowSequence::LongStart | WindowSequence::EightShort),
                WindowSequence::LongStart,
            ) => Windowing::StopStart,
            (_, sequence) => Windowing::Standard(sequence),
        };
        let (_, mut block) =
            filterbank::symmetric(&channel.values, windowing, shape, info.window_shape.into());
        let tail = block.split_off(channel.values.len());
        if let Some(p) = previous {
            for (new, old) in block.iter_mut().zip(&p.tail) {
                *new += old;
            }
        }
        let index = self.channels.len();
        if !block.iter().chain(&tail).all(|v| v.is_finite()) {
            return Err(DecodeError::NonFinite { channel: index });
        }
        for (sample, value) in self.pcm.chunks_exact_mut(count).zip(block) {
            sample[index] = value;
        }
        self.channels.push(Overlap {
            info,
            noise: channel.noise,
            tail,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests;
