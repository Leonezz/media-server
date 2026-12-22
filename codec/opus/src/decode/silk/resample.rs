//! Causal 48 kHz interpolation for the LP layer (RFC 6716 §4.2.9).
//!
//! The filter design is implementation-defined. These three poles and
//! fourteen-tap numerators were fitted to the response of the reference
//! decoder to locally generated, low-level white noise. A single IIR
//! history supplies every phase. The extra integer delays bring the three
//! rates to the group delays in Table 54. No lookahead is required.

#[derive(Clone, Default)]
pub(super) struct Resampler {
    history: [f64; 21],
}

impl Resampler {
    pub(super) fn interpolate(
        &mut self,
        khz: usize,
        input: &[i16],
        output: &mut [f32],
        stride: usize,
    ) {
        // Unique phase offsets in twelfths are 0, 2, 3, 4, 6, 8, 9, 10.
        let (delay, phases): (usize, &[usize]) = match khz {
            8 => (0, &[0, 1, 3, 4, 5, 7]),
            12 => (4, &[0, 2, 4, 6]),
            _ => (7, &[0, 3, 5]),
        };
        for (&sample, group) in input.iter().zip(output.chunks_mut(stride * phases.len())) {
            let feedback: f64 = FEEDBACK.iter().zip(&self.history).map(|(a, x)| a * x).sum();
            self.history.rotate_right(1);
            self.history[0] = f64::from(sample) / 32768. - feedback;
            let past = &self.history[delay..delay + 14];
            for (destination, &phase) in group.iter_mut().step_by(stride).zip(phases) {
                let value: f64 = PHASES[phase].iter().zip(past).map(|(b, x)| b * x).sum();
                *destination = value.clamp(-1., 1.) as f32;
            }
        }
    }
}

const FEEDBACK: [f64; 3] = [1.83359, 1.06837, 0.19718];
const PHASES: [[f64; 14]; 8] = [
    [
        0.,
        0.,
        0.00029656,
        0.03810425,
        0.49812883,
        1.58859024,
        1.61363345,
        0.40005959,
        -0.04402825,
        0.00560352,
        -0.00071120,
        0.00010665,
        -0.00001732,
        0.00000816,
    ],
    [
        0.,
        -0.00000655,
        0.00067981,
        0.06652039,
        0.65764943,
        1.72360201,
        1.43843626,
        0.24731642,
        -0.04034957,
        0.00700263,
        -0.00132680,
        0.00027671,
        -0.00005599,
        0.00001453,
    ],
    [
        0.,
        0.00001552,
        0.00115375,
        0.08594918,
        0.74554368,
        1.77465391,
        1.33866250,
        0.18381259,
        -0.03571867,
        0.00686657,
        -0.00141395,
        0.00030175,
        -0.00006858,
        0.00001436,
    ],
    [
        -0.00000148,
        0.00005167,
        0.00191107,
        0.10947900,
        0.83776503,
        1.81301982,
        1.23319323,
        0.12910370,
        -0.03009113,
        0.00633705,
        -0.00138049,
        0.00030383,
        -0.00006664,
        0.00001232,
    ],
    [
        -0.00000622,
        0.00006926,
        0.00459090,
        0.17100800,
        1.03171969,
        1.84866232,
        1.01263650,
        0.04512890,
        -0.01780318,
        0.00463413,
        -0.00108286,
        0.00023967,
        -0.00005451,
        0.00000687,
    ],
    [
        -0.00001346,
        0.00005968,
        0.01008858,
        0.25479583,
        1.22977228,
        1.82634007,
        0.79182589,
        -0.00794932,
        -0.00704635,
        0.00239724,
        -0.00061761,
        0.00014362,
        -0.00002825,
        0.00000481,
    ],
    [
        -0.00000913,
        0.00009649,
        0.01450233,
        0.30592022,
        1.32659735,
        1.79328212,
        0.68552475,
        -0.02453236,
        -0.00267691,
        0.00137796,
        -0.00039183,
        0.00009260,
        -0.00001747,
        0.,
    ],
    [
        -0.00000156,
        0.00016916,
        0.02041079,
        0.36342333,
        1.41967584,
        1.74618685,
        0.58402785,
        -0.03550965,
        0.00087719,
        0.00050448,
        -0.00018729,
        0.00004949,
        -0.00000501,
        0.00000331,
    ],
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nominal_delays_and_frame_boundaries() {
        let mut input = [0; 160];
        input[0] = 16384;
        for (khz, delay_ms) in [(8, 0.538), (12, 0.692), (16, 0.706)] {
            let factor = 48 / khz;
            let mut combined = vec![0.; input.len() * factor];
            Resampler::default().interpolate(khz, &input, &mut combined, 1);
            let dc: f64 = combined.iter().map(|&v| f64::from(v)).sum();
            let delay = combined
                .iter()
                .enumerate()
                .map(|(i, &v)| i as f64 * f64::from(v))
                .sum::<f64>()
                / dc;
            assert!((delay - 48. * delay_ms).abs() < 0.1);
            assert!((dc - 0.5 * factor as f64).abs() < 0.001);
            let mut split = vec![0.; combined.len()];
            let mut resampler = Resampler::default();
            for (samples, target) in input.chunks(40).zip(split.chunks_mut(40 * factor)) {
                resampler.interpolate(khz, samples, target, 1);
            }
            assert_eq!(combined, split);
        }
    }
}
