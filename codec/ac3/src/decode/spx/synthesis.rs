//! High-frequency coefficient synthesis (ETSI TS 102 366, E.2.6.3–4).
use std::ops::Range;

use super::{
    Attenuation, Coordinates, Extension, SUBBANDS, SpectralExtensionInfo, SpxBand, begin, bin, end,
};
use crate::decode::spectrum::{Dither, Spectrum};

impl Coordinates {
    fn band(&self, index: usize, bins: &Range<usize>, stop: usize) -> SpxBand {
        let coord = &self.bands[index];
        // E.2.6.3 gives the normalized fraction. Fold the final x32 of
        // E.2.6.4.3 into the scale, including the exponent-15 exception.
        let numerator = if coord.spxcoexp == 15 {
            f32::from(coord.spxcomant) * 8.
        } else {
            f32::from(4 + coord.spxcomant) * 4.
        };
        let exponent = coord.spxcoexp + 3 * self.mstrspxco;
        let center = (bins.start + bins.end) as f32 / 2.;
        SpxBand {
            bins: bins.start as u16..bins.end as u16,
            gain: numerator / (1u32 << exponent) as f32,
            noise_fraction: (center / stop as f32 - f32::from(self.spxblnd) / 32.).clamp(0., 1.),
        }
    }
}

impl Extension {
    pub(in crate::decode) fn info(
        &self,
        ch: usize,
        attenuation: Option<Attenuation>,
        frame_end: usize,
    ) -> Option<SpectralExtensionInfo> {
        let strategy = self.strategy.as_ref()?;
        let coordinates = self.coordinates.get(ch)?.as_ref()?;
        let stop = end(strategy.spxendf);
        let mut sources = vec![
            strategy.origin.bits(frame_end),
            coordinates.origin.bits(frame_end),
        ];
        if let Some(setting) = attenuation {
            sources.push(setting.origin.bits(frame_end));
        }
        for join in &self.joins[begin(strategy.spxbegf) + 1..stop] {
            if let Some(origin) = join.origin {
                sources.push(origin.bits(frame_end));
            }
        }
        sources.sort_unstable_by_key(|range| range.start);
        Some(SpectralExtensionInfo {
            copy_start: bin(usize::from(strategy.spxstrtf)) as u16,
            blend_code: coordinates.spxblnd,
            master_code: coordinates.mstrspxco,
            attenuation_code: attenuation.map(|v| v.code),
            bands: self
                .bands
                .iter()
                .enumerate()
                .map(|(i, bins)| coordinates.band(i, bins, bin(stop)))
                .collect(),
            sources,
        })
    }

    pub(in crate::decode) fn expand(
        &self,
        channels: &mut [Spectrum],
        attenuation: &[Option<Attenuation>],
        noise: &mut Dither,
    ) {
        let Some(strategy) = &self.strategy else {
            return;
        };
        let copy_start = bin(usize::from(strategy.spxstrtf));
        let start = bin(begin(strategy.spxbegf));
        let stop = bin(end(strategy.spxendf));
        for (ch, spectrum) in channels.iter_mut().enumerate() {
            let Some(coords) = &self.coordinates[ch] else {
                continue;
            };
            let values = &mut spectrum.coefficients;
            let mut cursor = copy_start;
            let mut rms = [0.; SUBBANDS];
            let mut notch = [false; SUBBANDS];
            // Translate first. A band that does not fit starts again at
            // copy_start and may wrap several times inside the same band.
            for (i, bins) in self.bands.iter().enumerate() {
                if i == 0 || cursor + bins.len() > start {
                    cursor = copy_start;
                    notch[i] = true;
                }
                let mut energy = 0.;
                for bin in bins.clone() {
                    if cursor == start {
                        cursor = copy_start;
                    }
                    let sample = values[cursor];
                    values[bin] = sample;
                    energy += sample * sample;
                    cursor += 1;
                }
                rms[i] = (energy / bins.len() as f32).sqrt();
            }
            // Table E.2.12 is a five-tap symmetric attenuation in steps
            // of 1/15 octave. Its input is the unblended copy, after RMS.
            if let Some(setting) = attenuation[ch] {
                let a = (-f32::from(1 + setting.code) / 15.).exp2();
                let weights = [a, a * a, a * a * a, a * a, a];
                for (i, bins) in self.bands.iter().enumerate() {
                    if notch[i] {
                        for (v, scale) in values[bins.start - 2..bins.start + 3]
                            .iter_mut()
                            .zip(weights)
                        {
                            *v *= scale;
                        }
                    }
                }
            }
            for (i, bins) in self.bands.iter().enumerate() {
                let band = coords.band(i, bins, stop);
                let signal = (1. - band.noise_fraction).sqrt();
                let level = rms[i] * band.noise_fraction.sqrt();
                for v in &mut values[bins.clone()] {
                    *v = (*v * signal + noise.unit_variance() * level) * band.gain;
                }
            }
        }
    }
}
