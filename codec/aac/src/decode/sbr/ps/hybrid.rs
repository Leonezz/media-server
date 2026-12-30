//! §8.6.4.3–5. Low QMF bands are split by a 13-tap hybrid filter.
//! Decorrelate each resulting subband, attenuating transients according
//! to the power history of the entire associated parameter band.

use std::{f64::consts::PI, sync::OnceLock};

use num::complex::Complex64 as C;

use super::super::qmf::hybrid;

pub(super) struct Band {
    pub analysis: hybrid::Band,
    pub parameter: usize,
    pub conjugate: bool,
    delay: usize,
    allpass: Option<Allpass>,
}

struct Allpass {
    rotation: C,
    links: [(C, f64); 3],
}

impl Allpass {
    fn new(wide: bool, k: usize) -> Self {
        // Tables 8.39–42. Center frequencies are measured in QMF bands.
        let freq = match (wide, k) {
            (false, 0..=9) => [-3., -1., 1., 3., 5., 7., 10., 14., 18., 22.][k] / 8.,
            (true, 0..=8) => (2 * k + 1) as f64 / 12.,
            (true, 9..=11) => (2. * k as f64 - 23.) / 12.,
            (true, 12..=19) => [17., 19., 5., 7., 9., 11., 13., 15.][k - 12] / 8.,
            (true, 20..=31) => {
                [9., 11., 13., 7., 17., 11., 13., 15., 17., 19., 21., 15.][k - 20] / 4.
            }
            _ => k as f64 + 0.5 - if wide { 27. } else { 7. },
        };
        let rotation = |q| C::from_polar(1., -PI * q * freq);
        let decay = 1. - 0.05 * k.saturating_sub(if wide { 32 } else { 10 }) as f64;
        let links = [
            (0.43, 0.65143905753106),
            (0.75, 0.56471812200776),
            (0.347, 0.48954165955695),
        ]
        .map(|(q, a)| (rotation(q), decay * a));
        Self {
            rotation: rotation(0.39),
            links,
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Delay {
    input: [C; 14],
    stages: [[C; 5]; 3],
}

impl Band {
    pub fn plan(wide: bool) -> &'static [Self] {
        static NORMAL: OnceLock<Vec<Band>> = OnceLock::new();
        static WIDE: OnceLock<Vec<Band>> = OnceLock::new();
        let cache = if wide { &WIDE } else { &NORMAL };
        cache.get_or_init(|| {
            let count = if wide { 91 } else { 71 };
            let allpass = if wide { 50 } else { 30 };
            (0..count)
                .map(|k| Self {
                    analysis: hybrid::Band::new(wide, k),
                    parameter: group(wide, k),
                    conjugate: if wide { (9..=11).contains(&k) } else { k < 2 },
                    delay: if k < allpass {
                        2
                    } else if k < allpass + 12 {
                        14
                    } else {
                        1
                    },
                    allpass: (k < allpass).then(|| Allpass::new(wide, k)),
                })
                .collect()
        })
    }

    pub fn decorrelate(&self, input: C, state: &mut Delay) -> C {
        let mut x = state.input[self.delay - 1];
        state.input[..self.delay].rotate_right(1);
        state.input[0] = input;
        if let Some(filter) = &self.allpass {
            x *= filter.rotation;
            for (i, &(q, gain)) in filter.links.iter().enumerate() {
                let delay = &mut state.stages[i][..3 + i];
                delay.rotate_right(1);
                let y = q * delay[0] - x * gain;
                delay[0] = x + y * gain;
                x = y;
            }
        }
        x
    }
}

#[derive(Clone, Default)]
pub(super) struct Transient {
    peak: f64,
    average: f64,
    excess: f64,
}

impl Transient {
    pub fn attenuation(&mut self, power: f64) -> f64 {
        self.peak = (0.76592833836465 * self.peak).max(power);
        self.average += 0.25 * (power - self.average);
        self.excess += 0.25 * (self.peak - power - self.excess);
        if self.excess * 1.5 > self.average {
            self.average / (self.excess * 1.5)
        } else {
            1.
        }
    }
}

/// Tables 8.48 and 8.49, including the folded negative frequencies.
fn group(wide: bool, k: usize) -> usize {
    if wide {
        const LOW: [usize; 32] = [
            0, 1, 2, 3, 4, 5, 6, 6, 7, 2, 1, 0, 10, 10, 4, 5, 6, 7, 8, 9, 10, 11, 12, 9, 14, 11,
            12, 13, 14, 15, 16, 13,
        ];
        match k {
            0..=31 => LOW[k],
            32..=37 => k - 16,
            38..=47 => 22 + (k - 38) / 2,
            48..=59 => 27 + (k - 48) / 3,
            60..=67 => 31 + (k - 60) / 4,
            _ => 33,
        }
    } else {
        match k {
            0..=1 => 1 - k,
            2..=15 => k - 2,
            16..=17 => 14,
            18..=20 => 15,
            21..=24 => 16,
            25..=29 => 17,
            30..=41 => 18,
            _ => 19,
        }
    }
}
