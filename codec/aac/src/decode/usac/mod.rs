//! Native USAC frequency-domain and linear prediction synthesis (ISO/IEC 23003-3:2020).
//!
//! A decoder owns one continuous stream. Output is unclipped, interleaved
//! in configured element order, before loudness normalization, edit lists
//! or container trimming. One outer access unit yields one output frame.
mod evidence;
mod lpd;
mod spectrum;
mod stereo;

pub use super::filterbank::Windowing;
use super::{filterbank, sbr};
pub use crate::sbr::ScaleKind as SbrScaleKind;
use crate::{
    errors::AACCodecError,
    mpeg4_configuration::usac_specific_config::UsacConfig,
    usac_frame::{
        BandTable, ChannelPrefix, CoreElement, CorePrefix, FdTools, FrameContext, FrameElement,
        IcsInfo, LpdPrefix, SecondChannel, Side, SynthesisHistory, SynthesisLimit, TransformShape,
        UsacFrame, WindowSequence,
    },
};
use bytes::Bytes;
use evidence::Capture;
pub use evidence::{
    ChannelEvidence, CoreEvidence, DecodedFrame, FdEvidence, FdInput, LpdBlockEvidence,
    LpdEvidence, LpdInput, LpdKind,
};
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
    #[error("USAC SBR at bit {bit} has no valid patch layout")]
    SbrPatches { bit: usize },
    #[error("USAC SBR at bit {bit}, channel {channel} cannot predict band edge {edge}")]
    SbrPrediction { bit: usize, channel: u8, edge: u8 },
    #[error(
        "USAC SBR at bit {bit}, channel {channel}, {kind:?} row {row}, band {band} has invalid scale {value}"
    )]
    SbrScale {
        bit: usize,
        channel: u8,
        kind: SbrScaleKind,
        row: usize,
        band: usize,
        value: i16,
    },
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
            Self::SbrPatches { bit } => reason!("aac.usac.sbr_patches", bit),
            Self::SbrPrediction { bit, channel, edge } => {
                reason!("aac.usac.sbr_prediction", bit, channel, edge)
            }
            Self::SbrScale {
                bit,
                channel,
                kind,
                row,
                band,
                value,
            } => {
                let name = match kind {
                    SbrScaleKind::Envelope => "envelope",
                    SbrScaleKind::Noise => "noise",
                };
                reason!(
                    "aac.usac.sbr_scale",
                    bit,
                    channel,
                    kind = name,
                    row,
                    band,
                    value
                )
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
    syntax: SynthesisHistory,
    signal: Signal,
}

#[derive(Default)]
struct Signal {
    elements: Vec<ElementHistory>,
    sbr: Vec<sbr::Channel>,
}

enum ElementHistory {
    Single(ChannelHistory),
    Separate([ChannelHistory; 2]),
    Stereo(PairHistory),
}

// A pair shares spectral prediction only when both channels use FD.
// All other channels keep the same per-side state as an SCE.
enum ChannelHistory {
    Fd(Overlap),
    Lpd(Box<lpd::State>),
}

impl ChannelHistory {
    fn previous(&self) -> Previous<'_> {
        match self {
            Self::Fd(overlap) => Previous::Fd(Some(overlap)),
            Self::Lpd(state) => Previous::Lpd(state),
        }
    }
}

#[derive(Clone, Copy)]
enum Previous<'a> {
    Fd(Option<&'a Overlap>),
    Lpd(&'a lpd::State),
}

impl<'a> Previous<'a> {
    fn single(history: Option<&'a ElementHistory>) -> Result<Self, DecodeError> {
        match history {
            Some(ElementHistory::Single(channel)) => Ok(channel.previous()),
            None => Ok(Self::Fd(None)),
            _ => Err(DecodeError::Layout),
        }
    }

    fn pair(history: Option<&'a ElementHistory>) -> Result<[Self; 2], DecodeError> {
        match history {
            Some(ElementHistory::Separate(pair)) => {
                Ok(pair.each_ref().map(ChannelHistory::previous))
            }
            Some(ElementHistory::Stereo(pair)) => {
                Ok([Self::Fd(Some(&pair.left)), Self::Fd(Some(&pair.right))])
            }
            None => Ok([Self::Fd(None); 2]),
            _ => Err(DecodeError::Layout),
        }
    }

    fn noise(self) -> Option<Noise> {
        match self {
            Self::Fd(fd) => fd.map(|p| p.noise),
            Self::Lpd(state) => Some(state.noise),
        }
    }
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
    // Retain the right wing only once. Its final slope depends on
    // whether the next channel is another transform or ACELP.
    half: Vec<f32>,
}

impl Overlap {
    fn fd_samples(&self) -> impl Iterator<Item = f32> {
        Windowing::Standard(self.info.window_sequence)
            .outgoing_samples(&self.half, self.info.window_shape.into())
    }
}

impl Decoder {
    pub fn try_new(config: &UsacConfig) -> Result<Self, DecodeError> {
        config.check_synthesis()?;
        Ok(Self {
            config: config.clone(),
            history: None,
        })
    }

    pub fn config(&self) -> &UsacConfig {
        &self.config
    }

    /// Drop arithmetic, prediction, overlap, noise and QMF state together on a discontinuity.
    pub fn reset(&mut self) {
        self.history = None;
    }

    /// Independent frames still need the previous overlap or predictor
    /// state in a continuous run. Only cold starts consume embedded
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
            .map_or(ctx, |h| ctx.with_synthesis_history(&h.syntax));
        let frame = UsacFrame::decode_with_exact(bytes, ctx)?;
        let mut primed = Signal::default();
        for child in frame.synthesis_priming(ctx)? {
            primed = self.synthesize(child, &primed, None)?.signal;
        }
        let previous = self.history.as_ref().map_or(&primed, |h| &h.signal);
        let output = self.synthesize(&frame, previous, capture)?;
        // Publish both syntax and synthesis state only after the last
        // channel and every contributing child have succeeded.
        self.history = Some(History {
            syntax: frame
                .synthesis_history(&self.config)
                .ok_or(DecodeError::Layout)?,
            signal: output.signal,
        });
        Ok(output.pcm)
    }

    fn synthesize(
        &self,
        frame: &UsacFrame,
        previous: &Signal,
        mut capture: Option<&mut Capture>,
    ) -> Result<Output, DecodeError> {
        if let Some(bit) = frame.missing_synthesis_history(!previous.elements.is_empty()) {
            return Err(DecodeError::MissingHistory { bit });
        }
        let table = BandTable::new(&self.config);
        let count = self.config.core_channels();
        let mut output = Output {
            signal: Signal {
                elements: Vec::with_capacity(frame.elements.len()),
                sbr: Vec::new(),
            },
            next: 0,
            pcm: vec![0.; count * table.core_samples()],
        };
        for element in &frame.elements {
            let FrameElement::Channel { core, .. } = element else {
                continue;
            };
            let prior = previous.elements.get(output.signal.elements.len());
            let state =
                output.push_element(&self.config, table, core, prior, capture.as_deref_mut())?;
            output.signal.elements.push(state);
        }
        if output.next != count {
            return Err(DecodeError::Layout);
        }
        if self.config.frame_length().has_sbr() {
            let rendered = sbr::render_usac(
                &self.config,
                frame,
                &previous.sbr,
                &output.pcm,
                capture.as_deref().map(|c| c.inputs_back),
            )?;
            if let Some(capture) = capture {
                capture.sbr = rendered.evidence;
            }
            output.signal.sbr = rendered.channels;
            output.pcm = rendered.pcm;
        }
        Ok(output)
    }
}

struct Output {
    signal: Signal,
    next: usize,
    pcm: Vec<f32>,
}

impl Output {
    fn push_element(
        &mut self,
        config: &UsacConfig,
        table: BandTable,
        core: &CorePrefix,
        prior: Option<&ElementHistory>,
        mut capture: Option<&mut Capture>,
    ) -> Result<ElementHistory, DecodeError> {
        let bit = core.bits.start;
        let count = config.core_channels();
        let mut individual = |prefix: &ChannelPrefix, side, previous: Previous<'_>| match prefix {
            ChannelPrefix::FrequencyDomain(fd) => {
                if !matches!(fd.tools, FdTools::Individual { .. }) {
                    return Err(DecodeError::Layout);
                }
                let mut channel =
                    Channel::new(table, &fd.fd_channel_stream, None, side, previous, bit)?;
                channel.filter();
                self.push(&channel, count, &core.bits, capture.as_deref_mut())
                    .map(ChannelHistory::Fd)
            }
            ChannelPrefix::LinearPrediction(lpd) => self
                .push_lpd(
                    config,
                    lpd,
                    previous,
                    side,
                    &core.bits,
                    capture.as_deref_mut(),
                )
                .map(ChannelHistory::Lpd),
        };
        match &core.element {
            CoreElement::Single(channel) => {
                individual(channel, Side::First, Previous::single(prior)?)
                    .map(ElementHistory::Single)
            }
            CoreElement::Lfe(fd) => {
                let mut channel =
                    Channel::new(table, fd, None, Side::First, Previous::single(prior)?, bit)?;
                channel.filter();
                let overlap = self.push(&channel, count, &core.bits, capture)?;
                Ok(ElementHistory::Single(ChannelHistory::Fd(overlap)))
            }
            CoreElement::Pair {
                first,
                second: Some(SecondChannel::Separate(second)),
            } => {
                let [left, right] = Previous::pair(prior)?;
                Ok(ElementHistory::Separate([
                    individual(first, Side::First, left)?,
                    individual(second, Side::Second, right)?,
                ]))
            }
            CoreElement::Pair {
                first: ChannelPrefix::FrequencyDomain(fd),
                second: Some(SecondChannel::Stereo(second)),
            } => {
                let FdTools::Stereo(tools) = &fd.tools else {
                    return Err(DecodeError::Layout);
                };
                let [left, right] = Previous::pair(prior)?;
                let stereo = match prior {
                    Some(ElementHistory::Stereo(pair)) => Some(pair),
                    _ => None,
                };
                let mut a = Channel::new(
                    table,
                    &fd.fd_channel_stream,
                    Some(tools),
                    Side::First,
                    left,
                    bit,
                )?;
                let mut b = Channel::new(table, second, Some(tools), Side::Second, right, bit)?;
                let prediction = stereo::reconstruct(&mut a, &mut b, tools, stereo, bit)?;
                Ok(ElementHistory::Stereo(PairHistory {
                    left: self.push(&a, count, &core.bits, capture.as_deref_mut())?,
                    right: self.push(&b, count, &core.bits, capture)?,
                    prediction,
                    last_window: [a.into_last_window(), b.into_last_window()],
                }))
            }
            _ => Err(DecodeError::Layout),
        }
    }

    fn interleave(&mut self, count: usize, block: &[f32]) -> Result<(), DecodeError> {
        if self.next >= count || block.len() != self.pcm.len() / count {
            return Err(DecodeError::Layout);
        }
        for (sample, &value) in self.pcm.chunks_exact_mut(count).zip(block) {
            sample[self.next] = value;
        }
        self.next += 1;
        Ok(())
    }

    fn push_lpd(
        &mut self,
        config: &UsacConfig,
        prefix: &LpdPrefix,
        previous: Previous<'_>,
        side: Side,
        bits: &std::ops::Range<usize>,
        capture: Option<&mut Capture>,
    ) -> Result<Box<lpd::State>, DecodeError> {
        let out = lpd::decode(
            config,
            prefix,
            previous,
            bits,
            self.next,
            side,
            capture.as_ref().map(|c| c.inputs_back),
        )?;
        self.interleave(config.core_channels(), &out.pcm)?;
        if let Some(capture) = capture {
            capture.record_lpd(
                bits,
                prefix.bpf_control_info,
                out.measurements.ok_or(DecodeError::Layout)?,
                out.pcm,
            );
        }
        Ok(out.state)
    }

    fn push(
        &mut self,
        channel: &Channel<'_>,
        count: usize,
        bits: &std::ops::Range<usize>,
        capture: Option<&mut Capture>,
    ) -> Result<Overlap, DecodeError> {
        let info = channel.info;
        let previous = channel.previous;
        let windowing = channel.windowing();
        let shape = match previous {
            // §7.9.3.2 uses the same shape on both halves at startup.
            Previous::Fd(fd) => fd.map_or(info.window_shape, |p| p.info.window_shape),
            Previous::Lpd(_) => TransformShape::Sine,
        };
        let (imdct, mut block) = filterbank::symmetric(
            &channel.values,
            windowing,
            shape.into(),
            info.window_shape.into(),
        );
        let half = windowing.outgoing_half(&imdct, &block);
        let n = channel.values.len();
        if let Previous::Lpd(state) = previous {
            state.window(&imdct, &mut block[..n], info.is_short());
        }
        let measured = capture.map(|capture| (capture, block.clone()));
        block.truncate(n);
        match previous {
            Previous::Fd(Some(p)) => {
                for (new, old) in block.iter_mut().zip(p.fd_samples()) {
                    *new += old;
                }
            }
            Previous::Fd(None) => {}
            Previous::Lpd(state) => state.finish(&mut block, info.is_short(), channel.fac),
        }
        if let Some((capture, windowed)) = measured {
            let input = capture.fd_input(previous, bits, &block);
            capture.record_fd(channel, input, bits, windowing, imdct, windowed);
        }
        let index = self.next;
        if !block.iter().chain(&half).all(|v| v.is_finite()) {
            return Err(DecodeError::NonFinite { channel: index });
        }
        self.interleave(count, &block)?;
        Ok(Overlap {
            bits: bits.clone(),
            info,
            noise: channel.noise,
            half,
        })
    }
}

#[cfg(test)]
mod tests;
