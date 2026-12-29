//! Native USAC frequency-domain synthesis (ISO/IEC 23003-3:2020).
//!
//! A decoder owns one continuous stream. Output is unclipped, interleaved
//! in configured element order, before loudness normalization, edit lists
//! or container trimming. One outer access unit yields one core frame.
mod spectrum;
mod stereo;

use super::filterbank::{self, Windowing};
use crate::{
    errors::AACCodecError,
    mpeg4_configuration::usac_specific_config::{Element, ExtensionType, FrameLength, UsacConfig},
    usac_frame::{
        BandTable, ChannelPrefix, CoreElement, Extension, FdHistory, FdTools, FrameContext,
        FrameElement, FrameEnd, IcsInfo, PreRoll, SecondChannel, Side, TransformShape, UsacFrame,
        WindowSequence,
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
    #[error("USAC prediction coefficient overflow at bit {bit}, group {group}, band {band}")]
    PredictionOverflow { bit: usize, group: usize, band: u8 },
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
            Self::PredictionOverflow { bit, group, band } => {
                reason!("aac.usac.prediction_overflow", bit, group, band)
            }
            Self::NonFinite { channel } => reason!("aac.usac.non_finite", channel),
        })
    }
}

pub struct Decoder {
    config: UsacConfig,
    history: Option<History>,
}

struct History {
    syntax: FdHistory,
    elements: Vec<ElementHistory>,
}

enum ElementHistory {
    Single(Overlap),
    Pair(PairHistory),
}

struct PairHistory {
    left: Overlap,
    right: Overlap,
    prediction: stereo::Prediction,
    // The current direction determines which downmix to form. Retain
    // both reconstructed channels, even if this AU did not predict.
    last_window: [Vec<f32>; 2],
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

    /// Drop arithmetic, prediction, overlap and noise history together on a discontinuity.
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
            .map_or(ctx, |h| ctx.with_fd_history(&h.syntax));
        let frame = UsacFrame::decode_with_exact(bytes, ctx)?;
        let previous = self
            .history
            .as_ref()
            .map_or(&[][..], |h| h.elements.as_slice());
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
                        primed = self.synthesize(child, &primed)?.elements;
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
            syntax: frame.fd_history(&self.config).ok_or(DecodeError::Layout)?,
            elements: output.elements,
        });
        Ok(output.pcm)
    }

    fn synthesize(
        &self,
        frame: &UsacFrame,
        previous: &[ElementHistory],
    ) -> Result<Output, DecodeError> {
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
            elements: Vec::with_capacity(frame.elements.len()),
            next: 0,
            pcm: vec![0.; count * table.core_samples()],
        };
        for element in &frame.elements {
            let FrameElement::Channel { core, .. } = element else {
                continue;
            };
            let bit = core.bits.start;
            let prior = previous.get(output.elements.len());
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
                    let previous = match prior {
                        Some(ElementHistory::Pair(pair)) => Some(pair),
                        None => None,
                        Some(ElementHistory::Single(_)) => return Err(DecodeError::Layout),
                    };
                    let left = previous.map(|p| &p.left);
                    let right = previous.map(|p| &p.right);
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
                    let prediction = stereo::reconstruct(&mut a, &mut b, tools, previous, bit)?;
                    let pair = PairHistory {
                        left: output.push(&a, left, count)?,
                        right: output.push(&b, right, count)?,
                        prediction,
                        last_window: [a.into_last_window(), b.into_last_window()],
                    };
                    output.elements.push(ElementHistory::Pair(pair));
                    continue;
                }
                _ => {
                    return Err(DecodeError::Unsupported {
                        bit,
                        tool: Tool::Lpd,
                    });
                }
            };
            let left = match prior {
                Some(ElementHistory::Single(overlap)) => Some(overlap),
                None => None,
                Some(ElementHistory::Pair(_)) => return Err(DecodeError::Layout),
            };
            let mut channel =
                Channel::new(table, single, None, Side::First, left.map(|p| p.noise), bit)?;
            channel.filter();
            let overlap = output.push(&channel, left, count)?;
            output.elements.push(ElementHistory::Single(overlap));
        }
        if output.next != count {
            return Err(DecodeError::Layout);
        }
        Ok(output)
    }
}

struct Output {
    elements: Vec<ElementHistory>,
    next: usize,
    pcm: Vec<f32>,
}

impl Output {
    fn push(
        &mut self,
        channel: &Channel<'_>,
        previous: Option<&Overlap>,
        count: usize,
    ) -> Result<Overlap, DecodeError> {
        let info = channel.info;
        let windowing = resolved_windowing(info, previous.map(|p| p.info));
        // §7.9.3.2 uses the same shape on both halves at startup.
        let shape = previous.map_or(info.window_shape, |p| p.info.window_shape);
        let (_, mut block) = filterbank::symmetric(
            &channel.values,
            windowing,
            shape.into(),
            info.window_shape.into(),
        );
        let tail = block.split_off(channel.values.len());
        if let Some(p) = previous {
            for (new, old) in block.iter_mut().zip(&p.tail) {
                *new += old;
            }
        }
        let index = self.next;
        if !block.iter().chain(&tail).all(|v| v.is_finite()) {
            return Err(DecodeError::NonFinite { channel: index });
        }
        for (sample, value) in self.pcm.chunks_exact_mut(count).zip(block) {
            sample[index] = value;
        }
        self.next += 1;
        Ok(Overlap {
            info,
            noise: channel.noise,
            tail,
        })
    }
}

fn resolved_windowing(info: IcsInfo, previous: Option<IcsInfo>) -> Windowing {
    match (previous.map(|p| p.window_sequence), info.window_sequence) {
        (
            Some(WindowSequence::LongStart | WindowSequence::EightShort),
            WindowSequence::LongStart,
        ) => Windowing::StopStart,
        (_, sequence) => Windowing::Standard(sequence),
    }
}

#[cfg(test)]
mod tests;
