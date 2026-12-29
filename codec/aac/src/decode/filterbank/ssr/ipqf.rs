//! Four-band SSR synthesis filter, ISO/IEC 14496-3 §4.6.12.3.4.
//! The full convolution includes the contribution to later raw blocks.

use std::{f64::consts::PI, sync::OnceLock};

use super::{BANDS, LONG};

// Table 4.164. The second half reflects the first around 47.5.
const HALF: [f64; 48] = [
    9.765529100757551e-5,
    1.3809589379038567e-4,
    9.840074925662353e-5,
    -8.667154478233572e-5,
    -4.6217998911921346e-4,
    -1.0211814095158174e-3,
    -1.6772149340010668e-3,
    -2.253333895141108e-3,
    -2.4987888343213967e-3,
    -2.139081596676188e-3,
    -9.559539745459777e-4,
    1.1172111530118943e-3,
    3.909130912734858e-3,
    6.963570342011867e-3,
    9.559544215947834e-3,
    1.081576654002136e-2,
    9.87705149917153e-3,
    6.156256729132736e-3,
    -4.179394606362971e-4,
    -9.212874309770764e-3,
    -1.883077587336902e-2,
    -2.7226498457701823e-2,
    -3.2022840857588906e-2,
    -3.099633252775461e-2,
    -2.2656858741499447e-2,
    -6.803111385896335e-3,
    1.5085400948280744e-2,
    3.975099338827274e-2,
    6.244536362943674e-2,
    7.762232774872133e-2,
    7.996833849613293e-2,
    6.561549306847558e-2,
    3.331365830088269e-2,
    -1.4691563058190206e-2,
    -7.230789047533415e-2,
    -1.2993222541703875e-1,
    -1.7551641029040532e-1,
    -1.9626543957670528e-1,
    -1.807333067021503e-1,
    -1.2097653136035738e-1,
    -1.4377370758549035e-2,
    1.3522730742860303e-1,
    3.1737852699301633e-1,
    5.159002179848223e-1,
    7.108002037976138e-1,
    8.80906324884448e-1,
    1.0068321641150089e0,
    1.0737914947736096e0,
];
const TAPS: usize = 2 * HALF.len();
const PERIOD: usize = 2 * BANDS;
const OUTPUT: usize = 2 * LONG * BANDS + TAPS - BANDS;

// Modulation changes sign every eight taps. Within these eight, the
// four distinct cosines have arguments proportional to 3, 1, 5 and 7.
// Store the alternating sign in the prototype, independent of the input.
struct Kernel {
    modulation: [[f64; BANDS]; BANDS],
    taps: [f64; TAPS],
}

impl Kernel {
    fn get() -> &'static Self {
        static KERNEL: OnceLock<Kernel> = OnceLock::new();
        KERNEL.get_or_init(|| Self {
            modulation: [3., 1., 5., 7.].map(|phase| {
                std::array::from_fn(|b| ((2 * b + 1) as f64 * phase * PI / 16.).cos())
            }),
            taps: std::array::from_fn(|j| {
                let value = HALF[j.min(TAPS - 1 - j)];
                if (j / PERIOD).is_multiple_of(2) {
                    value
                } else {
                    -value
                }
            }),
        })
    }
}

/// Filtering commutes with overlap-add. Emit this block's whole response
/// and let the shared overlap buffer carry its final 92 extra samples.
pub(super) fn synthesize(bands: &[[f32; 2 * LONG]; BANDS]) -> Vec<f32> {
    let kernel = Kernel::get();
    let mut pcm = vec![0_f64; OUTPUT];
    for k in 0..2 * LONG {
        let [a, b, c, d] = kernel.modulation.map(|weights| {
            weights
                .iter()
                .zip(bands)
                .map(|(w, x)| w * f64::from(x[k]))
                .sum::<f64>()
        });
        let phases = [a, b, b, a, c, d, -d, -c];
        let start = BANDS * k;
        let out = &mut pcm[start..start + TAPS];
        for (values, taps) in out
            .as_chunks_mut::<PERIOD>()
            .0
            .iter_mut()
            .zip(kernel.taps.as_chunks::<PERIOD>().0)
        {
            for i in 0..PERIOD {
                values[i] += phases[i] * taps[i];
            }
        }
    }
    pcm.into_iter().map(|v| v as f32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_polyphase_tap_matches_the_modulated_prototype() {
        for band in 0..BANDS {
            let mut input = [[0.; 2 * LONG]; BANDS];
            input[band][0] = 1.;
            input[band][2 * LONG - 1] = -1.;
            let pcm = synthesize(&input);
            for j in 0..TAPS {
                let coeff = HALF[j.min(TAPS - 1 - j)];
                let angle = (2 * band + 1) as f64 * (2. * j as f64 - 3.) * PI / 16.;
                let expected = (coeff * angle.cos()) as f32;
                assert!((pcm[j] - expected).abs() < 1e-7);
                assert!((pcm[OUTPUT - TAPS + j] + expected).abs() < 1e-7);
            }
            assert!(pcm[TAPS..OUTPUT - TAPS].iter().all(|&v| v == 0.));
        }
    }
}
