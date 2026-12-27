//! IMDCT, block switching and overlap/add (ETSI TS 102 366, clause 6.9.4).
//! Both transform lengths use the same unnormalised radix-2 inverse FFT.

use std::{
    array,
    f64::consts::{PI, TAU},
    sync::OnceLock,
};

#[derive(Clone, Copy, Default)]
struct Complex {
    re: f32,
    im: f32,
}

impl Complex {
    fn phase(angle: f64) -> Self {
        let (sin, cos) = angle.sin_cos();
        Self {
            re: cos as f32,
            im: sin as f32,
        }
    }

    fn rotate(self, other: Self) -> Self {
        Self {
            re: self.re * other.re - self.im * other.im,
            im: self.im * other.re + self.re * other.im,
        }
    }
}

struct Plan {
    long: [Complex; 128],
    short: [Complex; 64],
    roots: [Complex; 64],
    window: [f32; 256],
}

impl Plan {
    fn new() -> Self {
        Self {
            long: array::from_fn(|k| Complex::phase(TAU * (k as f64 + 0.125) / 512.)),
            short: array::from_fn(|k| Complex::phase(TAU * (k as f64 + 0.125) / 256.)),
            roots: array::from_fn(|k| Complex::phase(TAU * k as f64 / 128.)),
            window: window(),
        }
    }

    fn inverse<const M: usize>(
        &self,
        coefficients: &[f32],
        rotations: &[Complex; M],
        stride: usize,
    ) -> [Complex; M] {
        let mut data = [Complex::default(); M];
        // Pre-rotate in bit-reversed order. The two minus signs of the
        // standard's pre/post rotations cancel by linearity.
        for (k, &rotation) in rotations.iter().enumerate() {
            let pair = Complex {
                re: coefficients[(2 * M - 1 - 2 * k) * stride],
                im: coefficients[2 * k * stride],
            };
            data[k.reverse_bits() >> (usize::BITS - M.ilog2())] = pair.rotate(rotation);
        }
        let mut size = 2;
        while size <= M {
            for group in data.chunks_exact_mut(size) {
                let (lo, hi) = group.split_at_mut(size / 2);
                for (j, (a, b)) in lo.iter_mut().zip(hi).enumerate() {
                    let rotated = b.rotate(self.roots[j * (128 / size)]);
                    b.re = a.re - rotated.re;
                    b.im = a.im - rotated.im;
                    a.re += rotated.re;
                    a.im += rotated.im;
                }
            }
            size *= 2;
        }
        for (value, &rotation) in data.iter_mut().zip(rotations) {
            *value = value.rotate(rotation);
        }
        data
    }
}

/// Generate the Kaiser-Bessel derived window of table 6.33 (alpha = 5)
/// without rounding it to the five digits printed in the table.
fn window() -> [f32; 256] {
    let mut total = 0.;
    let cumulative: [f64; 256] = array::from_fn(|n| {
        let x = n as f64 / 128. - 1.;
        let z = (2.5 * PI).powi(2) * (1. - x * x);
        let mut term = 1.;
        let mut bessel = 1.;
        for k in 1..=32 {
            term *= z / f64::from(k * k);
            bessel += term;
        }
        total += bessel;
        total
    });
    // The normalizer also includes the right endpoint I0(0).
    cumulative.map(|sum| (sum / (total + 1.)).sqrt() as f32)
}

pub(super) fn synthesize(
    coefficients: &[f32; 256],
    switched: bool,
    overlap: &mut [f32; 256],
    pcm: &mut [f32],
    stride: usize,
    unclipped: bool,
    mut window: Option<&mut super::Window>,
) {
    static PLAN: OnceLock<Plan> = OnceLock::new();
    let plan = PLAN.get_or_init(Plan::new);
    let (long, even, odd);
    let (first, second, shift): (&[Complex], &[Complex], usize) = if switched {
        even = plan.inverse(coefficients, &plan.short, 2);
        odd = plan.inverse(&coefficients[1..], &plan.short, 2);
        (&even, &odd, 0)
    } else {
        long = plan.inverse(coefficients, &plan.long, 1);
        (&long, &long, 64)
    };
    let mut emit = |idx: usize, head: f32, tail: f32| {
        let current = head * plan.window[idx];
        let previous = overlap[idx];
        let value = 2. * (current + previous);
        if let Some(window) = &mut window {
            window.current[idx] = 2. * current;
            window.previous[idx] = 2. * previous;
        }
        pcm[idx * stride] = if unclipped {
            value
        } else {
            value.clamp(-1., 1.)
        };
        overlap[idx] = tail * plan.window[255 - idx];
    };
    // Long blocks use opposite halves of one transform. Switched blocks
    // use the even transform for this head and the odd one for the next tail.
    for k in 0..64 {
        let rev = 63 - k;
        emit(2 * k, -first[shift + k].im, -second[shift + k].re);
        emit(2 * k + 1, first[rev].re, second[rev].im);
        emit(128 + 2 * k, -first[k].re, second[k].im);
        emit(129 + 2 * k, first[shift + rev].im, -second[shift + rev].re);
    }
}
