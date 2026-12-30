//! ISO/IEC 14496-3 §8.6.4.3. Hybrid analysis shared by PS and
//! USAC 2-1-2. The caller owns the six past and six following rows.
use super::C;
use std::f64::consts::PI;
const ZERO: C = C::new(0., 0.);

pub(in crate::decode) struct Band {
    pub source: usize,
    filter: Option<[C; 13]>,
}

impl Band {
    pub fn new(wide: bool, k: usize) -> Self {
        let (source, filter) = filter(wide, k);
        Self { source, filter }
    }

    pub fn analyze<const N: usize>(&self, samples: &[[C; N]]) -> C {
        let Some(taps) = &self.filter else {
            return samples[6][self.source];
        };
        // The six following low-frequency slots are already available
        // from the SBR analysis delay (Annex 8.A.3).
        taps.iter()
            .zip(samples.iter().rev())
            .map(|(&h, v)| h * v[self.source])
            .sum()
    }
}
fn filter(wide: bool, k: usize) -> (usize, Option<[C; 13]>) {
    // Tables 8.37 and 8.38. Only store the left half of symmetric kernels.
    let (p, count, q) = match (wide, k) {
        (false, 0..=5) => (0, 8, [6, 7, 0, 1, 2, 3][k]),
        (false, 6..=7) => (1, 2, 7 - k),
        (false, 8..=9) => (2, 2, k - 8),
        (true, 0..=11) => (0, 12, k),
        (true, 12..=19) => (1, 8, k - 12),
        (true, 20..=31) => (2 + (k - 20) / 4, 4, k % 4),
        _ => return (k - if wide { 27 } else { 7 }, None),
    };
    let coeff = match (wide, count) {
        (false, 8) => [
            0.00746082949812,
            0.02270420949825,
            0.04546865930473,
            0.07266113929591,
            0.09885108575264,
            0.11793710567217,
            0.125,
        ],
        (false, _) => [
            0.,
            0.01899487526049,
            0.,
            -0.07293139167538,
            0.,
            0.30596630545168,
            0.5,
        ],
        (true, 12) => [
            0.04081179924692,
            0.03812810994926,
            0.05144908135699,
            0.06399831151592,
            0.07428313801106,
            0.08100347892914,
            1. / 12.,
        ],
        (true, 8) => [
            0.01565675600122,
            0.03752716391991,
            0.05417891378782,
            0.08417044116767,
            0.10307344158036,
            0.12222452249753,
            0.125,
        ],
        (true, _) => [
            -0.05908211155639,
            -0.04871498374946,
            0.,
            0.07778723915851,
            0.16486303567403,
            0.23279856662996,
            0.25,
        ],
    };
    let mut taps = [ZERO; 13];
    for (n, tap) in taps.iter_mut().enumerate() {
        let h = coeff[n.min(12 - n)];
        let angle = 2. * PI * (n as f64 - 6.) / f64::from(count);
        if count == 2 {
            *tap = C::new(h * (angle * q as f64).cos(), 0.);
        } else {
            *tap = C::from_polar(h, angle * (q as f64 + 0.5));
            // Figure 8.20 combines q=2 with 5 and q=3 with 4.
            if !wide && (k == 4 || k == 5) {
                *tap += C::from_polar(h, angle * (7.5 - q as f64));
            }
        }
    }
    (p, Some(taps))
}
