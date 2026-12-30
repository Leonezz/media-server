//! Native USAC frequency-domain synthesis (ISO/IEC 23003-3:2020).
//!
//! A decoder owns one continuous stream. Output is unclipped, interleaved
//! in configured element order, before loudness normalization, edit lists
//! or container trimming. One outer access unit yields one core frame.
mod evidence;
mod spectrum;
mod stereo;

use super::filterbank;
pub use super::filterbank::Windowing;
use crate::{
    errors::AACCodecError,
    mpeg4_configuration::usac_specific_config::UsacConfig,
    usac_frame::{
        BandTable, ChannelPrefix, CoreElement, FdHistory, FdTools, FrameContext, FrameElement,
        FrameEnd, IcsInfo, SecondChannel, Side, SynthesisLimit, TransformShape, UsacFrame,
        WindowSequence,
    },
};
use bytes::Bytes;
use evidence::Capture;
pub use evidence::{ChannelEvidence, DecodedFrame};
use spectrum::{Channel, Noise};
use thiserror::Error;
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("USAC syntax: {0}")]
    Syntax(#[from] AACCodecError),
    #[error("{0}")]
    Limit(#[from] SynthesisLimit),
    #[error("USAC synthesized channels disagree with the prepared layout")]
    Layout,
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
            Self::Limit(ref e) => return e.diagnostic(),
            Self::Layout => reason!("aac.usac.layout"),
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
    // The physical element is still needed if a PCM-only request is
    // followed by a selected-sample analysis. Never retain its bytes.
    bits: std::ops::Range<usize>,
    info: IcsInfo,
    noise: Noise,
    tail: Vec<f32>,
}

impl Decoder {
    pub fn try_new(config: &UsacConfig) -> Result<Self, DecodeError> {
        config.check_fd_synthesis()?;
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
        self.decode_inner(bytes, None)
    }

    fn decode_inner(
        &mut self,
        bytes: Bytes,
        capture: Option<&mut Capture>,
    ) -> Result<Vec<f32>, DecodeError> {
        let ctx = FrameContext::new(&self.config);
        let ctx = self
            .history
            .as_ref()
            .map_or(ctx, |h| ctx.with_fd_history(&h.syntax));
        let frame = UsacFrame::decode_with_exact(bytes, ctx)?;
        let mut primed = Vec::new();
        for child in frame.fd_priming(ctx)? {
            primed = self.synthesize(child, &primed, None)?.elements;
        }
        let previous = self
            .history
            .as_ref()
            .map_or(primed.as_slice(), |h| h.elements.as_slice());
        let output = self.synthesize(&frame, previous, capture)?;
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
        mut capture: Option<&mut Capture>,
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
            let mut emit = |channel: &Channel<'_>, prior: Option<&Overlap>| {
                output.push(channel, prior, count, &core.bits, capture.as_deref_mut())
            };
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
                        left: emit(&a, left)?,
                        right: emit(&b, right)?,
                        prediction,
                        last_window: [a.into_last_window(), b.into_last_window()],
                    };
                    output.elements.push(ElementHistory::Pair(pair));
                    continue;
                }
                _ => return Err(DecodeError::Layout),
            };
            let left = match prior {
                Some(ElementHistory::Single(overlap)) => Some(overlap),
                None => None,
                Some(ElementHistory::Pair(_)) => return Err(DecodeError::Layout),
            };
            let mut channel =
                Channel::new(table, single, None, Side::First, left.map(|p| p.noise), bit)?;
            channel.filter();
            let overlap = emit(&channel, left)?;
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
        bits: &std::ops::Range<usize>,
        capture: Option<&mut Capture>,
    ) -> Result<Overlap, DecodeError> {
        let info = channel.info;
        let windowing = resolved_windowing(info, previous.map(|p| p.info));
        // §7.9.3.2 uses the same shape on both halves at startup.
        let shape = previous.map_or(info.window_shape, |p| p.info.window_shape);
        let (imdct, mut block) = filterbank::symmetric(
            &channel.values,
            windowing,
            shape.into(),
            info.window_shape.into(),
        );
        if let Some(capture) = capture {
            capture.record(channel, previous, bits, windowing, imdct, &block);
        }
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
            bits: bits.clone(),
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
