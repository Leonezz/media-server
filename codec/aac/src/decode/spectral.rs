//! AAC spectral reconstruction before the filterbank. See ISO/IEC
//! 14496-3 §§4.6.1–2, 4.6.6, 4.6.8–9 and 4.6.13.

use super::{
    ChannelEvidence, CouplingEvidence, CouplingPoint, DecodeError, RawDataBlock, StereoBand,
    TnsFilter, filterbank::Overlap, prediction,
};

/// PNS specifies noise energy and correlation, leaving the random generator
/// to the decoder. The elementary-stream ordinal chooses a repeatable vector
/// even if decoding starts only a few blocks before the requested one.
pub(super) struct Noise(u64);

impl Noise {
    pub(super) fn new(frame: u64) -> Self {
        Self(
            frame
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .wrapping_add(0x243f_6a88_85a3_08d3)
                .max(1),
        )
    }

    fn fill(&mut self, target: &mut [f32], amplitude: f32) {
        let mut power = 0.;
        for value in target.iter_mut() {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            *value = (self.0 as i64) as f32 / i64::MAX as f32;
            power += *value * *value;
        }
        let scale = amplitude / power.sqrt();
        for v in target {
            *v *= scale;
        }
    }
}

impl RawDataBlock {
    pub(super) fn spectra(
        &mut self,
        noise: &mut Noise,
        evidence: bool,
        prediction: &mut prediction::Update<'_>,
    ) -> Result<(), DecodeError> {
        for channel in &mut self.channels {
            inverse_quantize(channel, noise);
        }
        let mut remaining = self.channels.as_mut_slice();
        while let Some((first, rest)) = remaining.split_first_mut() {
            if first.common_window {
                // Only the two adjacent channels of the same CPE can share
                // a window. Their grouping and band boundaries are identical.
                let (second, tail) = rest
                    .split_first_mut()
                    .expect("paired individual channel streams");
                stereo(first, second, prediction)?;
                remaining = tail;
            } else {
                if let Some(update) = prediction.main() {
                    update.output(first)?;
                }
                remaining = rest;
            }
        }
        self.channels.sort_unstable_by_key(|ch| ch.channel);
        for coupling in &mut self.coupling {
            inverse_quantize(&mut coupling.source, noise);
            prediction.coupling(&mut coupling.source)?;
            filter(&mut coupling.source);
            finish(&mut coupling.source, evidence)?;
            if coupling.point == CouplingPoint::BeforeTns {
                coupling.mix_spectra(&mut self.channels);
            }
        }
        for channel in &mut self.channels {
            prediction.long_term(channel)?;
            filter(channel);
        }
        for coupling in &self.coupling {
            if coupling.point == CouplingPoint::AfterTns {
                coupling.mix_spectra(&mut self.channels);
            }
        }
        for channel in &mut self.channels {
            finish(channel, evidence)?;
        }
        Ok(())
    }
}

fn filter(channel: &mut ChannelEvidence) {
    for filter in &channel.tns_filters {
        filter.apply(&mut channel.spectrum, Tns::Synthesis);
    }
}

fn finish(channel: &mut ChannelEvidence, evidence: bool) -> Result<(), DecodeError> {
    if !channel.spectrum.iter().all(|v| v.is_finite()) {
        return Err(DecodeError::NonFinite {
            channel: channel.channel,
        });
    }
    if evidence {
        for band in &mut channel.bands {
            let sum: f64 = channel.spectrum[band.lines.clone()]
                .iter()
                .map(|&v| f64::from(v).powi(2))
                .sum();
            band.energy = sum.min(f64::from(f32::MAX)) as f32;
        }
    }
    Ok(())
}

impl ChannelEvidence {
    /// Keep channel selection in the codec. A coupled target sees the
    /// common source and its own selector and gains, even in a shared CPE.
    pub fn core_inputs(&self, coupling: &[CouplingEvidence]) -> super::CoreInputs {
        let mut transform = Vec::with_capacity(3);
        if !self.header_bits.is_empty() {
            transform.push(self.header_bits.clone());
        }
        transform.push(self.bits.clone());
        transform.extend(self.stereo_peer.clone());
        let mut independent = Vec::new();
        for cce in coupling {
            let dst = if cce.point == CouplingPoint::TimeDomain {
                &mut independent
            } else if cce.source.bands.iter().any(|b| b.codebook != 0) {
                &mut transform
            } else {
                continue;
            };
            let before = dst.len();
            for target in &cce.targets {
                if !target.channels.contains(&self.channel) {
                    continue;
                }
                if dst.len() == before {
                    dst.extend(cce.shared_inputs());
                }
                if !dst[before..].contains(&target.selection_bits) {
                    dst.push(target.selection_bits.clone());
                }
                if !target.bits.is_empty() {
                    dst.push(target.bits.clone());
                }
            }
        }
        super::CoreInputs {
            transform,
            independent,
        }
    }
}

impl CouplingEvidence {
    /// Common CCE control and ICS ranges. The target selectors in the
    /// middle of the header and trailing gain lists belong to each route.
    pub fn shared_inputs(&self) -> impl Iterator<Item = std::ops::Range<usize>> {
        let header = &self.source.header_bits;
        let first = self
            .targets
            .first()
            .map_or(header.end, |t| t.selection_bits.start);
        let last = self
            .targets
            .last()
            .map_or(header.end, |t| t.selection_bits.end);
        [
            header.start..first,
            last..header.end,
            self.source.bits.clone(),
        ]
        .into_iter()
        .filter(|r| !r.is_empty())
    }

    fn mix_spectra(&self, channels: &mut [ChannelEvidence]) {
        // The CCE's own band table determines which lines it contributes.
        // The target may use different groupings or have no coded bands.
        for target in &self.targets {
            for &index in &target.channels {
                let dst = &mut channels[usize::from(index)].spectrum;
                for (i, band) in self.source.bands.iter().enumerate() {
                    if band.codebook == 0 {
                        continue;
                    }
                    let gain = if target.gains.len() == 1 {
                        target.gains[0]
                    } else {
                        target.gains[i]
                    };
                    for line in band.lines.clone() {
                        dst[line] += gain * self.source.spectrum[line];
                    }
                }
            }
        }
    }

    /// Independent switching has its own filterbank and overlap state.
    pub(super) fn mix_samples(
        &self,
        pcm: &mut [f32],
        width: usize,
        previous: Option<&Overlap>,
    ) -> Result<(), DecodeError> {
        for (i, samples) in pcm.chunks_exact_mut(width).enumerate() {
            let signal = self.source.windowed[i] + previous.map_or(0., |p| p.samples[i]);
            for target in &self.targets {
                let addition = signal * target.gains[0];
                for &channel in &target.channels {
                    let value = &mut samples[usize::from(channel)];
                    *value += addition;
                    if !value.is_finite() {
                        return Err(DecodeError::NonFinite { channel });
                    }
                }
            }
        }
        Ok(())
    }
}

fn inverse_quantize(channel: &mut ChannelEvidence, noise: &mut Noise) {
    channel.spectrum.resize(channel.quantized.len(), 0.);
    for band in &mut channel.bands {
        let output = &mut channel.spectrum[band.lines.clone()];
        let scale = f32::from(band.scalefactor) * 0.25;
        match band.codebook {
            0 => {}
            13 => {
                band.gain = scale.exp2();
                noise.fill(output, band.gain);
            }
            14 | 15 => {
                band.stereo = StereoBand::Intensity;
                let invert = band.ms_used
                    && channel.ms_mask_present == crate::raw_data_block::MsMask::PerBand;
                let out_of_phase = (band.codebook == 14) ^ invert;
                band.gain = if out_of_phase { -1. } else { 1. } * (-scale).exp2();
            }
            _ => {
                band.gain = (scale - 25.).exp2();
                for (value, &q) in output
                    .iter_mut()
                    .zip(&channel.quantized[band.lines.clone()])
                {
                    let v = f32::from(q);
                    *value = v * v.abs().cbrt() * band.gain;
                }
            }
        }
    }
}

fn stereo(
    left: &mut ChannelEvidence,
    right: &mut ChannelEvidence,
    prediction: &mut prediction::Update<'_>,
) -> Result<(), DecodeError> {
    let mut intensity = false;
    for (l, r) in left.bands.iter_mut().zip(&mut right.bands) {
        let mid = &mut left.spectrum[l.lines.clone()];
        let side = &mut right.spectrum[r.lines.clone()];
        if r.stereo == StereoBand::Intensity {
            right.stereo_peer = Some(left.bits.clone());
            intensity = true;
        } else if r.ms_used && l.noise && r.noise {
            right.stereo_peer = Some(left.bits.clone());
            l.stereo = StereoBand::CorrelatedNoise;
            r.stereo = StereoBand::CorrelatedNoise;
            let ratio = r.gain / l.gain;
            for (x, y) in mid.iter().zip(side) {
                *y = *x * ratio;
            }
        } else if r.ms_used && !l.noise && !r.noise {
            left.stereo_peer = Some(right.bits.clone());
            right.stereo_peer = Some(left.bits.clone());
            l.stereo = StereoBand::MidSide;
            r.stereo = StereoBand::MidSide;
            for (x, y) in mid.iter_mut().zip(side) {
                (*x, *y) = (*x + *y, *x - *y);
            }
        }
    }
    // M/S precedes frequency prediction. An intensity band uses the
    // reconstructed left spectrum to update the right predictor.
    let missing = if let Some(update) = prediction.main() {
        update.output(left)?
    } else {
        prediction::MissingLines::default()
    };
    if intensity {
        for band in &right.bands {
            if band.stereo == StereoBand::Intensity {
                for (dst, src) in right.spectrum[band.lines.clone()]
                    .iter_mut()
                    .zip(&left.spectrum[band.lines.clone()])
                {
                    *dst = *src * band.gain;
                }
            }
        }
    }
    if let Some(update) = prediction.main() {
        update.right(right, missing)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Tns {
    Analysis,
    Synthesis,
}

impl TnsFilter {
    /// A predicted spectrum passes through the analysis filter before
    /// masking and addition. Synthesis then runs on the combined signal.
    pub(super) fn analyze(&self, spectrum: &mut [f32]) {
        self.apply(spectrum, Tns::Analysis);
    }

    fn apply(&self, spectrum: &mut [f32], direction: Tns) {
        let lines = &mut spectrum[self.lines.clone()];
        let mut delay = [0f64; TnsFilter::MAIN_LONG_ORDER];
        let coef = &self.coefficients;
        if coef.is_empty() {
            return;
        }
        for step in 0..lines.len() {
            let index = if self.reverse {
                lines.len() - step - 1
            } else {
                step
            };
            let input = f64::from(lines[index]);
            let mut value = input;
            for (&a, &prior) in coef.iter().zip(&delay) {
                let term = f64::from(a) * prior;
                match direction {
                    Tns::Analysis => value += term,
                    Tns::Synthesis => value -= term,
                }
            }
            delay.copy_within(..coef.len() - 1, 1);
            delay[0] = match direction {
                Tns::Analysis => input,
                Tns::Synthesis => value,
            };
            lines[index] = value as f32;
        }
    }
}
