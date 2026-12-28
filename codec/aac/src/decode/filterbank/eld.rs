//! AAC-ELD synthesis. The asymmetric window spans four core periods.
//! The final quarter-period contributes no samples on the output grid.
//! ISO/IEC 14496-3:2019, subpart 4, low-delay filterbank.

use super::{Complex64, Transform};

mod window;

/// The cosine basis is centred at N/4 rather than shifted by N/2 as in
/// the regular inverse MDCT. Unfold the DCT-IV with even symmetry at zero
/// and a sign change every 2N. Keep the same time origin as the reference
/// PCM, including the N/2 samples of priming at the beginning of a stream.
pub(super) fn synthesize(spectrum: &[f32], capture: bool) -> (Vec<f32>, Vec<f32>) {
    let n = spectrum.len();
    let coefficients: &[f32] = match n {
        480 => &window::ELD_480,
        512 => &window::ELD_512,
        _ => unreachable!("checked ELD transform size"),
    };
    let q = n / 4;
    let mut raw = vec![0.; coefficients.len()];
    let mut scratch = vec![Complex64::default(); n];
    Transform::for_size(n).dct_iv(spectrum, &mut scratch, |k, value| {
        if k < q {
            raw[q - 1 - k] = -value;
        }
        raw[q + k] = -value;
        raw[q + 2 * n - 1 - k] = value;
        raw[q + 2 * n + k] = value;
        if k >= 2 * q {
            raw[q + 4 * n - 1 - k] = -value;
        }
    });
    let saved = if capture { raw.clone() } else { Vec::new() };
    for (value, gain) in raw.iter_mut().zip(coefficients) {
        *value *= gain;
    }
    (saved, raw)
}
