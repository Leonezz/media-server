//! §8.6.4.6. Differential parameters are mapped as integer indices.
//! Interpolation between envelope endpoints is on the complex matrices.

use std::f64::consts::{FRAC_PI_4, SQRT_2};

use num::complex::Complex64 as C;

use super::{Cues, Header};

pub(super) type Matrix = [C; 4];
const WIDE_FROM_NORMAL: [usize; 34] = [
    0, 0, 1, 2, 2, 3, 4, 4, 5, 5, 6, 7, 8, 8, 9, 9, 10, 11, 12, 13, 14, 14, 15, 15, 16, 16, 17, 17,
    18, 18, 18, 18, 19, 19,
];

fn expand(cues: &[i8], wide: bool) -> [i8; 34] {
    let mut out = [0; 34];
    if cues.len() == 34 || cues.len() == 17 {
        out[..cues.len()].copy_from_slice(cues);
        return out;
    }
    let repeat = if matches!(cues.len(), 5 | 10) { 2 } else { 1 };
    for (dest, &v) in out.chunks_exact_mut(repeat).zip(cues) {
        dest.fill(v);
    }
    if !wide {
        return out;
    }
    let mut mapped = WIDE_FROM_NORMAL.map(|i| out[i]);
    mapped[1] = (out[0] + out[1]) / 2;
    mapped[4] = (out[2] + out[3]) / 2;
    mapped
}

pub(super) fn remap(previous: &[Matrix], wide: bool) -> Vec<Matrix> {
    if previous.is_empty() {
        return vec![[C::default(); 4]; if wide { 34 } else { 20 }];
    }
    if wide {
        let mut out = WIDE_FROM_NORMAL.map(|i| previous[i]);
        for i in 0..4 {
            out[1][i] = (previous[0][i] + previous[1][i]) / 2.;
            out[4][i] = (previous[2][i] + previous[3][i]) / 2.;
        }
        return out.to_vec();
    }
    // Table 8.46. The first two pairs share a boundary band.
    let map: &[&[usize]] = &[
        &[0, 0, 1],
        &[1, 2, 2],
        &[3, 3, 4],
        &[4, 5, 5],
        &[6, 7],
        &[8, 9],
        &[10],
        &[11],
        &[12, 13],
        &[14, 15],
        &[16],
        &[17],
        &[18],
        &[19],
        &[20, 21],
        &[22, 23],
        &[24, 25],
        &[26, 27],
        &[28, 29, 30, 31],
        &[32, 33],
    ];
    map.iter()
        .map(|indices| {
            std::array::from_fn(|i| {
                indices.iter().map(|&b| previous[b][i]).sum::<C>() / indices.len() as f64
            })
        })
        .collect()
}

fn factors(ratio: f64, rho: f64, mix_b: bool) -> [f64; 4] {
    if mix_b {
        let rho = rho.max(0.05);
        let alpha = 0.5 * (2. * ratio * rho).atan2(ratio * ratio - 1.);
        let mu = (1. + 4. * (rho * rho - 1.) / (ratio + ratio.recip()).powi(2)).sqrt();
        let gamma = ((1. - mu) / (1. + mu)).sqrt().atan();
        let (sa, ca) = alpha.sin_cos();
        let (sg, cg) = gamma.sin_cos();
        [
            SQRT_2 * ca * cg,
            SQRT_2 * sa * cg,
            -SQRT_2 * sa * sg,
            SQRT_2 * ca * sg,
        ]
    } else {
        let c1 = (2. / (1. + ratio * ratio)).sqrt();
        let c2 = ratio * c1;
        let alpha = 0.5 * rho.acos();
        let beta = alpha * (c1 - c2) / SQRT_2;
        let (sl, cl) = (alpha + beta).sin_cos();
        let (sr, cr) = (beta - alpha).sin_cos();
        [cl * c2, cr * c1, sl * c2, sr * c1]
    }
}

#[derive(Clone)]
pub(super) struct Phase {
    ipd: [C; 2],
    opd: [C; 2],
}

impl Default for Phase {
    fn default() -> Self {
        let zero = [C::new(1., 0.); 2];
        Self {
            ipd: zero,
            opd: zero,
        }
    }
}

fn smooth(angles: &mut [C; 2], index: i8) -> f64 {
    let value = C::from_polar(1., FRAC_PI_4 * f64::from(index));
    let angle = (angles[0] * 0.25 + angles[1] * 0.5 + value).arg();
    *angles = [angles[1], value];
    angle
}

pub(super) fn matrices(header: Header, cues: &Cues, phases: &mut [Phase]) -> Vec<Matrix> {
    let iid = expand(&cues.iid, header.wide);
    let icc = expand(&cues.icc, header.wide);
    let ipd = expand(&cues.ipd, header.wide);
    let opd = expand(&cues.opd, header.wide);
    let mix_b = header.icc.is_some_and(|m| m >= 3);
    let nphase = if header.wide { 17 } else { 11 };
    phases
        .iter_mut()
        .enumerate()
        .map(|(i, phase)| {
            let c = 10.0f64.powf(header.intensity(iid[i]) / 20.);
            let h = factors(c, Header::coherence(icc[i]), mix_b);
            if i < nphase && !cues.ipd.is_empty() {
                let left = smooth(&mut phase.opd, opd[i]);
                let right = left - smooth(&mut phase.ipd, ipd[i]);
                std::array::from_fn(|j| C::from_polar(h[j], if j % 2 == 0 { left } else { right }))
            } else {
                *phase = Phase::default();
                h.map(|v| C::new(v, 0.))
            }
        })
        .collect()
}
