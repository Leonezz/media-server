//! AAC Main frequency-domain prediction. ISO/IEC 14496-3 §4.6.6,
//! ISO/IEC 13818-7:2004 §§13.3.2–3. No synthesis state belongs to the
//! syntax reader. An update is published only with the complete block.

use std::sync::Arc;

use super::{Origin, PredictionSource};
use crate::decode::{
    AacCoreConfig, ChannelEvidence, DecodeError, PredictorResetGroup, StereoBand, SynthesisMode,
    WindowSequence, bands::Bands,
};

const ATTENUATION: f32 = 61. / 64.;
const ADAPTATION: f32 = 29. / 32.;

/// The high word of binary32, with the original sign and exponent.
/// The six retained registers truncate. Only the gain and estimate round.
#[derive(Clone, Copy)]
struct Register(u16);

impl Register {
    const SHIFT: u32 = u16::BITS;
    const HALF: u32 = 1 << (Self::SHIFT - 1);

    fn truncate(value: f32) -> Self {
        Self((value.to_bits() >> Self::SHIFT) as u16)
    }

    fn get(self) -> f32 {
        f32::from_bits(u32::from(self.0) << Self::SHIFT)
    }

    fn round(value: f32, bias: u32) -> f32 {
        Self(((value.to_bits() + bias) >> Self::SHIFT) as u16).get()
    }

    fn reciprocal(variance: f32) -> f32 {
        // The inverse table has zero entries for exponents below 1.
        if variance < 2. {
            return 0.;
        }
        let ratio = ATTENUATION / variance;
        let low = (ratio.to_bits() >> Self::SHIFT) & 1;
        Self::round(ratio, Self::HALF - 1 + low)
    }
}

#[derive(Clone, Copy)]
struct Stage {
    delay: Register,
    correlation: Register,
    variance: Register,
}

impl Default for Stage {
    fn default() -> Self {
        Self {
            delay: Register::truncate(0.),
            correlation: Register::truncate(0.),
            variance: Register::truncate(1.),
        }
    }
}

impl Stage {
    fn gain(self) -> f32 {
        self.correlation.get() * Register::reciprocal(self.variance.get())
    }

    fn advance(self, error: f32, input: f32) -> Option<Self> {
        let r = self.delay.get();
        let correlation = ADAPTATION * self.correlation.get() + r * error;
        let variance = ADAPTATION * self.variance.get() + 0.5 * (r * r + error * error);
        let delay = ATTENUATION * input;
        (delay.is_finite() && correlation.is_finite() && variance.is_finite()).then(|| Self {
            delay: Register::truncate(delay),
            correlation: Register::truncate(correlation),
            variance: Register::truncate(variance),
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Line([Stage; 2]);

impl Line {
    fn reconstruct(self, spectral: &mut f32, enabled: bool) -> Option<Self> {
        let [first, second] = self.0;
        let gain = first.gain();
        let contribution = gain * first.delay.get();
        if enabled {
            let estimate = contribution + second.gain() * second.delay.get();
            if !estimate.is_finite() {
                return None;
            }
            *spectral += Register::round(estimate, Register::HALF);
        }
        let sample = *spectral;
        Some(Self([
            first.advance(sample, sample)?,
            second.advance(sample - contribution, first.delay.get() - gain * sample)?,
        ]))
    }
}

/// A short window is an explicit reset. An absent CCE does not reset its
/// predictor, and must not be mistaken for one after a discontinuity.
#[derive(Clone)]
enum Bank {
    Reset,
    Long(Arc<[Option<Line>]>),
}

#[derive(Clone, Copy)]
enum Gap {
    /// Neither registers nor the preceding overlap are available.
    Discontinuity,
    /// The first unavailable estimate affected this block's right half.
    Prediction {
        owner: PredictionSource,
        line: usize,
    },
}

pub(in crate::decode) struct History {
    banks: Vec<(PredictionSource, Bank)>,
    // A CCE may first appear long after the overlap has recovered.
    origin: Origin,
    gap: Option<Gap>,
}

impl History {
    pub(super) fn new(origin: Origin) -> Self {
        Self {
            origin,
            banks: Vec::new(),
            gap: matches!(origin, Origin::AfterLoss).then_some(Gap::Discontinuity),
        }
    }
}

/// Only an intensity band can depend on a missing peer estimate.
/// No allocation on an uninterrupted stream.
#[derive(Default)]
pub(in crate::decode) struct MissingLines(Vec<usize>);

pub(in crate::decode) struct Update<'a> {
    previous: &'a History,
    next: History,
    bands: Bands,
    count: usize,
}

impl<'a> Update<'a> {
    pub(super) fn new(config: AacCoreConfig, previous: &'a History) -> Self {
        Self {
            previous,
            next: History {
                banks: Vec::with_capacity(previous.banks.len().max(config.channels())),
                origin: previous.origin,
                gap: None,
            },
            bands: Bands::new(config, false),
            count: Bands::prediction_limit(config),
        }
    }

    pub(super) fn finish(mut self, mode: SynthesisMode) -> Result<History, DecodeError> {
        // Preroll never exports samples. Unknown estimates invalidate the
        // entire tail, even if TNS or coupling moves their contribution.
        if mode != SynthesisMode::Preroll {
            if let Some(Gap::Prediction { owner, line }) = self.next.gap {
                return Err(DecodeError::MissingPrediction { owner, line });
            }
            if self.previous.gap.is_some() {
                return Err(DecodeError::MissingOverlap);
            }
        }
        // Optional CCEs retain their last state by instance tag. The tag
        // namespace is bounded to four bits and only dormant banks are shared.
        for (owner, bank) in &self.previous.banks {
            if matches!(owner, PredictionSource::Coupling(_))
                && !self.next.banks.iter().any(|(id, _)| id == owner)
            {
                self.next.banks.push((*owner, bank.clone()));
            }
        }
        Ok(self.next)
    }

    pub(in crate::decode) fn output(
        &mut self,
        channel: &mut ChannelEvidence,
    ) -> Result<MissingLines, DecodeError> {
        self.apply(
            PredictionSource::Output(channel.channel),
            channel,
            MissingLines::default(),
        )
    }

    pub(in crate::decode) fn right(
        &mut self,
        channel: &mut ChannelEvidence,
        missing: MissingLines,
    ) -> Result<(), DecodeError> {
        self.apply(PredictionSource::Output(channel.channel), channel, missing)
            .map(drop)
    }

    pub(super) fn coupling(&mut self, channel: &mut ChannelEvidence) -> Result<(), DecodeError> {
        self.apply(
            PredictionSource::Coupling(channel.channel),
            channel,
            MissingLines::default(),
        )
        .map(drop)
    }

    fn apply(
        &mut self,
        owner: PredictionSource,
        channel: &mut ChannelEvidence,
        peer: MissingLines,
    ) -> Result<MissingLines, DecodeError> {
        let mut missing = MissingLines::default();
        // Short windows reset the entire bank, including bands above max_sfb.
        if channel.window_sequence == WindowSequence::EightShort {
            self.next.banks.push((owner, Bank::Reset));
            return Ok(missing);
        }
        let previous = self.previous.banks.iter().find(|(id, _)| *id == owner);
        let prior = |line: usize| match previous {
            Some((_, Bank::Long(lines))) => lines[line],
            None if matches!(self.previous.origin, Origin::AfterLoss) => None,
            _ => Some(Line::default()),
        };
        let mut next = Vec::with_capacity(self.bands.offset(self.count));
        let controls = channel.prediction.main();
        for index in 0..self.count {
            let range = self.bands.offset(index)..self.bands.offset(index + 1);
            let band = channel.bands.get(index);
            if band.is_some_and(|b| b.noise) {
                // §4.6.13.4. The noise realization never trains a predictor.
                next.resize(range.end, Some(Line::default()));
                continue;
            }
            // Intensity trains the right predictor from the reconstructed
            // left signal without adding its own estimate (§12.2.4).
            let intensity = band.is_some_and(|b| b.stereo == StereoBand::Intensity);
            let enabled = !intensity
                && controls
                    .and_then(|p| p.prediction_used.get(index))
                    .copied()
                    .unwrap_or(false);
            for line in range {
                let old = prior(line);
                let state = if intensity && peer.0.binary_search(&line).is_ok() {
                    None
                } else if let Some(old) = old {
                    Some(
                        old.reconstruct(&mut channel.spectrum[line], enabled)
                            .ok_or(DecodeError::NonFinite {
                                channel: channel.channel,
                            })?,
                    )
                } else {
                    if enabled {
                        self.next.gap.get_or_insert(Gap::Prediction { owner, line });
                        missing.0.push(line);
                    }
                    None
                };
                next.push(state);
            }
        }
        if let Some(group) = controls.and_then(|p| p.predictor_reset_group_number) {
            for state in next
                .iter_mut()
                .skip(usize::from(group.number() - 1))
                .step_by(usize::from(PredictorResetGroup::COUNT))
            {
                *state = Some(Line::default());
            }
        }
        self.next.banks.push((owner, Bank::Long(next.into())));
        Ok(missing)
    }
}
