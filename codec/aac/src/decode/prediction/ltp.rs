//! MPEG-4 AAC long-term prediction (§4.6.7). A channel reads only its
//! own reconstructed samples, before any independent time-domain mixing.

use super::{Origin, PredictionSource};
use crate::decode::{
    ChannelEvidence, CouplingEvidence, DecodeError, Decoder, LtpLag, Overlap, SynthesisMode,
    filterbank,
};

/// A missing estimate invalidates even the next overlap. With a known
/// tail, only the fully reconstructed suffix is safe to use for long lags.
enum Signal {
    Missing,
    Known(Box<[f32]>),
}

pub(in crate::decode) struct History {
    origin: Origin,
    signals: Vec<(PredictionSource, Signal)>,
}

impl History {
    pub(super) fn new(origin: Origin) -> Self {
        Self {
            origin,
            signals: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
enum Reference<'a> {
    Start,
    Missing,
    Known { past: &'a [f32], tail: &'a Overlap },
}

impl Reference<'_> {
    /// x_rec at negative indices is complete PCM. From zero it is the
    /// windowed right half of the prior IMDCT, followed by silence.
    fn estimate(self, ch: &ChannelEvidence, lag: usize, gain: f32) -> Option<Vec<f32>> {
        let Self::Known { past, tail } = self else {
            return None;
        };
        let start = past.len().checked_sub(lag)?;
        let signal = |i: usize| {
            let sample = if i < lag {
                past[start + i]
            } else {
                tail.samples.get(i - lag).copied().unwrap_or_default()
            };
            sample * gain
        };
        let mut spectrum = filterbank::analyze_prediction(ch, tail, signal);
        for filter in &ch.tns_filters {
            filter.analyze(&mut spectrum);
        }
        Some(spectrum)
    }

    fn append(self, ch: &ChannelEvidence) -> Result<Signal, DecodeError> {
        // The 11-bit lag is independent of frame length, including 960.
        let capacity = usize::from(LtpLag::MAX);
        let n = ch.spectrum.len();
        let keep = capacity - n;
        let mut samples = Vec::with_capacity(capacity);
        match self {
            Self::Missing => {
                // This block rebuilt the right half, but its left half
                // still overlaps unknown samples and cannot be replayed.
                return Ok(Signal::Known(Box::default()));
            }
            Self::Start => {
                samples.resize(keep, 0.);
                samples.extend_from_slice(&ch.windowed[..n]);
            }
            Self::Known { past, tail } => {
                samples.extend_from_slice(&past[past.len().saturating_sub(keep)..]);
                for (&head, &overlap) in ch.windowed[..n].iter().zip(&tail.samples) {
                    let value = head + overlap;
                    if !value.is_finite() {
                        return Err(DecodeError::NonFinite {
                            channel: ch.channel,
                        });
                    }
                    samples.push(value);
                }
            }
        }
        Ok(Signal::Known(samples.into_boxed_slice()))
    }
}

pub(in crate::decode) struct Update<'a> {
    previous: &'a History,
    outputs: &'a [Overlap],
    coupling: &'a [Overlap],
    mode: SynthesisMode,
    missing: Vec<PredictionSource>,
}

impl<'a> Update<'a> {
    pub(super) fn new(previous: &'a History, decoder: &'a Decoder, mode: SynthesisMode) -> Self {
        Self {
            previous,
            outputs: &decoder.history,
            coupling: &decoder.coupling_history,
            mode,
            missing: Vec::new(),
        }
    }

    fn reference(&self, owner: PredictionSource) -> Reference<'_> {
        let signal = self.previous.signals.iter().find(|(id, _)| *id == owner);
        let tail = match owner {
            PredictionSource::Output(channel) => self.outputs.get(usize::from(channel)),
            PredictionSource::Coupling(tag) => {
                self.coupling.iter().find(|state| state.tag == Some(tag))
            }
        };
        match (signal, tail) {
            (Some((_, Signal::Known(past))), Some(tail)) => Reference::Known { past, tail },
            (None, None) if matches!(self.previous.origin, Origin::StreamStart) => Reference::Start,
            _ => Reference::Missing,
        }
    }

    pub(super) fn apply(
        &mut self,
        owner: PredictionSource,
        ch: &mut ChannelEvidence,
    ) -> Result<(), DecodeError> {
        let reference = self.reference(owner);
        if matches!(reference, Reference::Start) {
            return Ok(());
        }
        if let Some(data) = ch.prediction.long_term() {
            // PNS overrides a signalled mask bit, including after loss.
            let active = ch
                .bands
                .iter()
                .zip(&data.ltp_long_used)
                .filter(|(band, used)| **used && !band.noise);
            if active.clone().next().is_some() {
                let lag = data.ltp_lag.samples();
                let Some(predicted) =
                    reference.estimate(ch, usize::from(lag), data.ltp_coef.gain())
                else {
                    if self.mode != SynthesisMode::Preroll {
                        return Err(DecodeError::MissingLtp { owner, lag });
                    }
                    self.missing.push(owner);
                    return Ok(());
                };
                for (band, _) in active {
                    for i in band.lines.clone() {
                        ch.spectrum[i] += predicted[i];
                    }
                }
            }
        }
        if matches!(reference, Reference::Missing) && self.mode != SynthesisMode::Preroll {
            return Err(DecodeError::MissingOverlap);
        }
        Ok(())
    }

    pub(super) fn finish(
        self,
        channels: &[ChannelEvidence],
        coupling: &[CouplingEvidence],
    ) -> Result<History, DecodeError> {
        let outputs = channels
            .iter()
            .map(|ch| (PredictionSource::Output(ch.channel), ch));
        let sources = coupling
            .iter()
            .map(|c| (PredictionSource::Coupling(c.source.channel), &c.source));
        let mut signals = Vec::with_capacity(channels.len() + coupling.len());
        for (owner, ch) in outputs.chain(sources) {
            let signal = if self.missing.contains(&owner) {
                Signal::Missing
            } else {
                self.reference(owner).append(ch)?
            };
            signals.push((owner, signal));
        }
        Ok(History {
            origin: self.previous.origin,
            signals,
        })
    }
}
