//! ISO/IEC 23003-3:2020 §§7.13.9–7.13.11. Convert line spectral
//! frequencies to cosine roots before interpolating ACELP subframes.
use super::{LineSpectrum, NYQUIST_HZ, ORDER};
use crate::{mpeg4_configuration::usac_specific_config::FrameLength, usac_frame::AcelpFrame};

/// A(z) in ascending powers of z^-1, including the leading 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LpCoefficients([f64; ORDER + 1]);

impl LpCoefficients {
    pub fn coefficients(&self) -> &[f64; ORDER + 1] {
        &self.0
    }

    fn from_roots(roots: [f64; ORDER]) -> Self {
        // A(z) = (P(z) + Q(z)) / 2. The terms of degree 17 cancel.
        // Accumulate in double precision: the two polynomials can be
        // much larger than their sum near the middle coefficients.
        let p = product(&roots, 0, 1.0);
        let q = product(&roots, 1, -1.0);
        Self(std::array::from_fn(|i| (p[i] + q[i]) * 0.5))
    }
}

// Start with 1 ± z^-1 and multiply by 1 - 2q z^-1 + z^-2 for
// alternating roots. Descending indices keep both source terms intact.
fn product(roots: &[f64; ORDER], offset: usize, sign: f64) -> [f64; ORDER + 2] {
    let mut p = [0.0; ORDER + 2];
    p[0] = 1.0;
    p[1] = sign;
    for (pair, &q) in roots.iter().skip(offset).step_by(2).enumerate() {
        for i in (2..=2 * pair + 3).rev() {
            p[i] += p[i - 2] - 2.0 * q * p[i - 1];
        }
        p[1] -= 2.0 * q;
    }
    p
}

impl LineSpectrum {
    fn roots(self) -> [f64; ORDER] {
        let scale = std::f64::consts::PI / f64::from(NYQUIST_HZ);
        self.0.map(|hz| (f64::from(hz) * scale).cos())
    }

    /// The filter at this boundary, before temporal interpolation.
    pub fn lp_filter(self) -> LpCoefficients {
        LpCoefficients::from_roots(self.roots())
    }

    /// Visit the midpoints of the three or four 64-sample subframes
    /// between the two boundaries of one ACELP division.
    pub fn acelp_filters(
        self,
        next: Self,
        frame: FrameLength,
    ) -> impl ExactSizeIterator<Item = LpCoefficients> {
        let old = self.roots();
        let new = next.roots();
        let count = AcelpFrame::subframe_count(frame);
        (0..count).map(move |i| {
            let t = (f64::from(i) + 0.5) / f64::from(count);
            LpCoefficients::from_roots(std::array::from_fn(|j| (1.0 - t) * old[j] + t * new[j]))
        })
    }
}

/// Exercises the polynomial identity independently of the transmitted
/// codebook. Equally spaced roots correspond to A(z) = 1.
#[cfg(test)]
#[test]
fn equally_spaced_roots_cancel_all_nonconstant_taps() {
    let roots = std::array::from_fn(|i| {
        (((i + 1) as f64) * std::f64::consts::PI / ((ORDER + 1) as f64)).cos()
    });
    let filter = LpCoefficients::from_roots(roots);
    assert_eq!(filter.coefficients()[0], 1.0);
    assert!(filter.coefficients()[1..].iter().all(|&x| x.abs() < 1e-11));
}
