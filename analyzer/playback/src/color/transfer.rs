//! SDR rendering for explicitly described wide-gamut signals.
//! ITU-R BT.2100 tables 4 and 5, BT.2446-1 Method A tables 2 and 3,
//! and the linear-light BT.2020 to BT.709 matrix in BT.2407 §2.2.
//! The target is an sRGB preview. No display or mastering data is inferred.

use std::sync::LazyLock;

use super::{DisplayMapping, YuvMatrix};

type Rgb = [f32; 3];

/// Fold the range and non-constant-luminance matrix into one transform
/// per picture. Identity samples are in G, B, R order.
enum Source {
    Gbr(f32),
    Yuv {
        black: f32,
        mid: f32,
        scale: f32,
        rv: f32,
        gu: f32,
        gv: f32,
        bu: f32,
    },
}

impl Source {
    fn new(matrix: YuvMatrix, depth: u8) -> Self {
        let max = ((1u32 << depth) - 1) as f32;
        let step = (1u32 << (depth - 8)) as f32;
        let (kr, kb) = match matrix {
            YuvMatrix::Identity => return Self::Gbr(1. / max),
            YuvMatrix::Bt709 | YuvMatrix::Bt709Full => (0.2126, 0.0722),
            YuvMatrix::Bt601 | YuvMatrix::Bt601Full => (0.299, 0.114),
            YuvMatrix::Bt2020 | YuvMatrix::Bt2020Full => (0.2627, 0.0593),
            YuvMatrix::Smpte240 | YuvMatrix::Smpte240Full => (0.212, 0.087),
        };
        let (black, white, excursion) = if matrix.full_range() {
            (0., max, max)
        } else {
            (16. * step, 219. * step, 224. * step)
        };
        let rv = 2. * (1. - kr) / excursion;
        let bu = 2. * (1. - kb) / excursion;
        let kg = 1. - kr - kb;
        Self::Yuv {
            black,
            mid: 128. * step,
            scale: 1. / white,
            rv,
            gu: -kb * bu / kg,
            gv: -kr * rv / kg,
            bu,
        }
    }

    #[inline]
    fn nonlinear(&self, samples: [u16; 3]) -> Rgb {
        let [y, u, v] = samples.map(f32::from);
        match *self {
            Self::Gbr(scale) => [v * scale, y * scale, u * scale],
            Self::Yuv {
                black,
                mid,
                scale,
                rv,
                gu,
                gv,
                bu,
            } => {
                let y = (y - black) * scale;
                let u = u - mid;
                let v = v - mid;
                [y + rv * v, y + gu * u + gv * v, y + bu * u].map(|v| v.clamp(0., 1.))
            }
        }
    }
}

// Only the first managed picture builds the immutable tables. Interpolate
// rather than discarding input precision at the 12-bit table boundaries.
struct Curve(Box<[f32]>);

impl Curve {
    const STEPS: usize = 4096;

    fn new(f: impl Fn(f64) -> f64) -> Self {
        Self(
            (0..=Self::STEPS)
                .map(|i| f(i as f64 / Self::STEPS as f64) as f32)
                .collect(),
        )
    }

    #[inline]
    fn at(&self, v: f32) -> f32 {
        let x = v.clamp(0., 1.) * Self::STEPS as f32;
        let i = (x as usize).min(Self::STEPS - 1);
        self.0[i] + (self.0[i + 1] - self.0[i]) * (x - i as f32)
    }
}

struct Tables {
    pq: Curve,
    hlg: Curve,
    gamma: Curve,
    inverse_gamma: Curve,
    tone: Curve,
    srgb: Curve,
    inverse_srgb: Curve,
}

const HDR_NITS: f64 = 1000.;
const SDR_NITS: f64 = 100.;

fn pq(v: f64) -> f64 {
    let t = v.powf(32. / 2523.);
    let light =
        ((t - 3424. / 4096.).max(0.) / (2413. / 128. - 2392. / 128. * t)).powf(16384. / 2610.);
    (light * 10000. / HDR_NITS).min(1.)
}

fn hlg(v: f64) -> f64 {
    const A: f64 = 0.17883277;
    let b = 1. - 4. * A;
    let c = 0.5 - A * (4. * A).ln();
    if v <= 0.5 {
        v * v / 3.
    } else {
        (((v - c) / A).exp() + b) / 12.
    }
}

fn tone(y: f64) -> f64 {
    let rho = |nits: f64| 1. + 32. * (nits / 10000.).powf(1. / 2.4);
    let p = ((rho(HDR_NITS) - 1.) * y).ln_1p() / rho(HDR_NITS).ln();
    let c = if p <= 0.7399 {
        1.077 * p
    } else if p < 0.9909 {
        (-1.151 * p + 2.7811) * p - 0.6302
    } else {
        0.5 * p + 0.5
    };
    (rho(SDR_NITS).powf(c) - 1.) / (rho(SDR_NITS) - 1.)
}

static TABLES: LazyLock<Tables> = LazyLock::new(|| Tables {
    pq: Curve::new(pq),
    hlg: Curve::new(hlg),
    // Index by sqrt(light) to retain precision close to black.
    gamma: Curve::new(|v| v.powf(2. / 2.4)),
    inverse_gamma: Curve::new(|v| v.powf(2.4)),
    tone: Curve::new(tone),
    srgb: Curve::new(|v| {
        if v <= 0.0031308 {
            12.92 * v
        } else {
            1.055 * v.powf(1. / 2.4) - 0.055
        }
    }),
    inverse_srgb: Curve::new(|v| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }),
});

#[inline]
fn luma([r, g, b]: Rgb) -> f32 {
    0.2627 * r + 0.678 * g + 0.0593 * b
}

impl Tables {
    // Method A operates on display light normalized to the reference
    // peak. Preserve chroma about luma with the Table 3 correction.
    #[inline]
    fn map_hdr(&self, light: Rgb) -> Rgb {
        let gamma = light.map(|x| self.gamma.at(x.sqrt()));
        let y = luma(gamma);
        if y == 0. {
            return [0.; 3];
        }
        let mapped = self.tone.at(y);
        let scale = mapped / (1.1 * y);
        let cr = (gamma[0] - y) * scale / 1.4746;
        let adjusted = mapped - (0.1 * cr).max(0.);
        gamma.map(|v| self.inverse_gamma.at(adjusted + scale * (v - y)))
    }
}

pub(super) struct Transform {
    source: Source,
    mapping: DisplayMapping,
    curves: &'static Tables,
}

impl Transform {
    pub(super) fn new(mapping: DisplayMapping, matrix: YuvMatrix, depth: u8) -> Option<Self> {
        if matches!(
            mapping,
            DisplayMapping::Matrix | DisplayMapping::Approximate
        ) {
            return None;
        }
        Some(Self {
            source: Source::new(matrix, depth),
            mapping,
            curves: &TABLES,
        })
    }

    #[inline]
    pub(super) fn rgb(&self, samples: [u16; 3]) -> (u8, u8, u8) {
        let v = self.source.nonlinear(samples);
        let lut = self.curves;
        let rgb = match self.mapping {
            DisplayMapping::Bt2020Pq => to_709(lut.map_hdr(v.map(|x| lut.pq.at(x)))),
            DisplayMapping::Bt2020Hlg => {
                let scene = v.map(|x| lut.hlg.at(x));
                // Reference black 0, peak 1000 cd/m², system gamma 1.2.
                let gain = luma(scene).powf(0.2);
                to_709(lut.map_hdr(scene.map(|x| x * gain)))
            }
            DisplayMapping::Bt2020Sdr => to_709(v.map(|x| lut.inverse_gamma.at(x))),
            DisplayMapping::DisplayP3 => p3_to_709(v.map(|x| lut.inverse_srgb.at(x))),
            DisplayMapping::Matrix | DisplayMapping::Approximate => {
                unreachable!("matrix-only path")
            }
        };
        let [r, g, b] = rgb.map(|x| (lut.srgb.at(x) * 255.).round() as u8);
        (r, g, b)
    }
}

// Linear-light primaries, D65. Clip to the target gamut only after the
// matrix multiplication. The output uses the sRGB transfer function.
#[inline]
fn to_709([r, g, b]: Rgb) -> Rgb {
    [
        1.660491 * r - 0.587641 * g - 0.072850 * b,
        -0.124550 * r + 1.1329 * g - 0.008349 * b,
        -0.018151 * r - 0.100579 * g + 1.11873 * b,
    ]
}

#[inline]
fn p3_to_709([r, g, b]: Rgb) -> Rgb {
    [
        1.22494 * r - 0.224940 * g,
        -0.042057 * r + 1.042057 * g,
        -0.019638 * r - 0.078636 * g + 1.098274 * b,
    ]
}
