//! AAC-LC spectral reconstruction before the filterbank. See ISO/IEC
//! 14496-3 §§4.6.1–2, 4.6.8–9 and 4.6.13.

use super::{ChannelEvidence, DecodeError, RawDataBlock, TnsFilter};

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
        mut self,
        noise: &mut Noise,
        evidence: bool,
    ) -> Result<Vec<ChannelEvidence>, DecodeError> {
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
                stereo(first, second);
                remaining = tail;
            } else {
                remaining = rest;
            }
        }
        for channel in &mut self.channels {
            for filter in &channel.tns_filters {
                tns(&mut channel.spectrum[filter.lines.clone()], filter);
            }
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
        }
        Ok(self.channels)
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
                let invert = band.mid_side && channel.ms_mask_present == 1;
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

fn stereo(left: &mut ChannelEvidence, right: &mut ChannelEvidence) {
    for (l, r) in left.bands.iter_mut().zip(&mut right.bands) {
        let mid = &mut left.spectrum[l.lines.clone()];
        let side = &mut right.spectrum[r.lines.clone()];
        let selected = r.mid_side;
        let ms = selected && !l.noise && !r.noise && !r.intensity;
        // The transmitted mask can mean phase inversion or noise
        // correlation. Report M/S only where the transform was applied.
        l.mid_side = ms;
        r.mid_side = ms;
        if r.intensity {
            for (x, y) in mid.iter().zip(side) {
                *y = *x * r.gain;
            }
        } else if selected && l.noise && r.noise {
            let ratio = r.gain / l.gain;
            for (x, y) in mid.iter().zip(side) {
                *y = *x * ratio;
            }
        } else if ms {
            for (x, y) in mid.iter_mut().zip(side) {
                (*x, *y) = (*x + *y, *x - *y);
            }
        }
    }
}

fn tns(lines: &mut [f32], filter: &TnsFilter) {
    let mut delay = [0f64; 12];
    let coef = &filter.coefficients;
    if coef.is_empty() {
        return;
    }
    for step in 0..lines.len() {
        let index = if filter.reverse {
            lines.len() - step - 1
        } else {
            step
        };
        let mut value = f64::from(lines[index]);
        for (&a, &prior) in coef.iter().zip(&delay) {
            value -= f64::from(a) * prior;
        }
        delay.copy_within(..coef.len() - 1, 1);
        delay[0] = value;
        lines[index] = value as f32;
    }
}
