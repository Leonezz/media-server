//! ISO/IEC 14496-3 §4.6.11. The synthesis transform and both symmetric
//! half-windows depend on the coefficient count, never on a particular stream.

mod eld;
pub(super) mod origins;
mod ssr;

use std::{f64::consts::PI, sync::OnceLock};

use num::complex::Complex64;

use super::{ChannelEvidence, DecodeError, Origin, SynthesisMode, WindowSequence, WindowShape};

pub(super) const PCM_SCALE: f64 = 32768.0;

pub(super) struct Overlap {
    pub tag: Option<u8>,
    pub samples: Vec<f32>,
    shape: WindowShape,
    context: Context,
}

// Window provenance is only available for direct full-band synthesis.
// The SSR filter instead carries the last gain fragment per subband.
enum Context {
    Plain,
    Traced(origins::History),
    Ssr(ssr::History),
}

// Both the synthesis kernel and its support intervals use the same
// centred ramps (ISO/IEC 14496-3 §4.6.11).
fn switched_ramp(n: usize) -> std::ops::Range<usize> {
    let short = n / 8;
    (n - short) / 2..(n + short) / 2
}

fn low_overlap_ramp(n: usize) -> std::ops::Range<usize> {
    let ramp = n / 4;
    (n - ramp) / 2..(n + ramp) / 2
}

// Increasing sine flank. A USAC domain change can require a slope
// that differs from both the previous FD window shape and its length.
pub(super) fn sine_slope(length: usize, index: usize) -> f32 {
    ((index as f64 + 0.5) * (PI / length as f64) * 0.5).sin() as f32
}

struct Transform {
    rotations: Vec<Complex64>,
    fft: Fourier,
    sine: Vec<f32>,
    alternate: Vec<f32>,
}

impl Transform {
    fn for_size(n: usize) -> &'static Self {
        static LONG: OnceLock<Transform> = OnceLock::new();
        static SHORT: OnceLock<Transform> = OnceLock::new();
        static LONG_960: OnceLock<Transform> = OnceLock::new();
        static SHORT_120: OnceLock<Transform> = OnceLock::new();
        static TCX_192: OnceLock<Transform> = OnceLock::new();
        static TCX_384: OnceLock<Transform> = OnceLock::new();
        static USAC_LONG: OnceLock<Transform> = OnceLock::new();
        static USAC_SHORT: OnceLock<Transform> = OnceLock::new();
        static FAC_48: OnceLock<Transform> = OnceLock::new();
        static FAC_64: OnceLock<Transform> = OnceLock::new();
        static LD_512: OnceLock<Transform> = OnceLock::new();
        static LD_480: OnceLock<Transform> = OnceLock::new();
        static SSR_LONG: OnceLock<Transform> = OnceLock::new();
        static SSR_SHORT: OnceLock<Transform> = OnceLock::new();
        let plan = match n {
            1024 => &LONG,
            128 => &SHORT,
            960 => &LONG_960,
            120 => &SHORT_120,
            768 => &USAC_LONG,
            384 => &TCX_384,
            192 => &TCX_192,
            96 => &USAC_SHORT,
            48 => &FAC_48,
            64 => &FAC_64,
            512 => &LD_512,
            480 => &LD_480,
            ssr::LONG => &SSR_LONG,
            ssr::SHORT => &SSR_SHORT,
            _ => unreachable!("validated transform size"),
        };
        plan.get_or_init(|| Self::new(n))
    }

    fn new(n: usize) -> Self {
        let unit = PI / n as f64;
        let rotations = (0..n / 2)
            .map(|i| Complex64::from_polar(1., unit * (i as f64 + 0.125)))
            .collect();
        let sine = (0..n).map(|i| sine_slope(n, i)).collect();
        Self {
            rotations,
            fft: Fourier::new(n / 2),
            sine,
            alternate: Self::alternate_window(n),
        }
    }

    fn alternate_window(n: usize) -> Vec<f32> {
        if matches!(n, 512 | 480) {
            // AAC-LD: flat tails around a quarter-length sine ramp.
            let ramp = low_overlap_ramp(n);
            let mut window = vec![0.; n];
            window[ramp.clone()].copy_from_slice(&Self::for_size(ramp.len()).sine);
            window[ramp.end..].fill(1.);
            return window;
        }
        let alpha = if n <= 128 { 6. } else { 4. };
        let mut prefix = Vec::with_capacity(n);
        let mut sum = 0.;
        for i in 0..=n {
            let t = 2. * i as f64 / n as f64 - 1.;
            sum += bessel_i0(PI * alpha * (1. - t * t).sqrt());
            if i < n {
                prefix.push(sum);
            }
        }
        prefix
            .into_iter()
            .map(|v| (v / sum).sqrt() as f32)
            .collect()
    }

    fn window(&self, shape: WindowShape) -> &[f32] {
        match shape {
            WindowShape::Sine => &self.sine,
            WindowShape::KaiserBessel | WindowShape::LowOverlap => &self.alternate,
            WindowShape::Eld => unreachable!("ELD uses the asymmetric filterbank"),
        }
    }

    fn window_short(
        &self,
        raw: &[f32],
        left: WindowShape,
        right: WindowShape,
        mut emit: impl FnMut(usize, f32),
    ) {
        let left = self.window(left);
        let right = self.window(right);
        let n = left.len();
        for j in 0..n {
            emit(j, raw[j] * left[j]);
            emit(n + j, raw[n + j] * right[n - 1 - j]);
        }
    }

    fn inverse(&self, spectrum: &[f32], out: &mut [f32], scratch: &mut [Complex64]) {
        let h = spectrum.len() / 2;
        self.dct_iv(spectrum, scratch, |k, v| {
            out[3 * h - 1 - k] = -v;
            if k < h {
                out[3 * h + k] = -v;
            } else {
                out[k - h] = v;
            }
        });
    }

    fn dct_iv(&self, spectrum: &[f32], scratch: &mut [Complex64], emit: impl FnMut(usize, f32)) {
        // 2 / (2n) is the ISO synthesis factor. Convert signed 16-bit
        // sample units to normalized floats without clipping or AGC.
        let scale = 1. / (spectrum.len() as f64 * PCM_SCALE);
        self.scaled_dct_iv(spectrum, scratch, scale, emit);
    }

    /// Fold the cosine transform into n/2 complex bins. Pairing input
    /// coefficient 2j with n-1-2j turns the second cosine into a sine.
    /// The same rotations then yield DCT-IV outputs 2k and n-1-2k as
    /// the real and imaginary components. Each filterbank unfolds its own shift.
    fn scaled_dct_iv(
        &self,
        spectrum: &[f32],
        scratch: &mut [Complex64],
        scale: f64,
        mut emit: impl FnMut(usize, f32),
    ) {
        let n = spectrum.len();
        let h = n / 2;
        let (input, bins) = scratch.split_at_mut(h);
        for (j, value) in input.iter_mut().enumerate() {
            let even = spectrum[2 * j];
            let odd = spectrum[n - 1 - 2 * j];
            *value = Complex64::new(even.into(), -f64::from(odd)) * self.rotations[j];
        }
        self.fft.run(input, bins);
        for (j, &bin) in bins.iter().enumerate() {
            let pair = bin * self.rotations[j] * scale;
            emit(2 * j, pair.re as f32);
            emit(n - 1 - 2 * j, pair.im as f32);
        }
    }
}

/// USAC FAC and TCX operate in signed sample units, with their own
/// synthesis factors and folding rules.
pub(super) fn dct_iv(spectrum: &[f32], scale: f64) -> Vec<f32> {
    let n = spectrum.len();
    let mut out = vec![0.; n];
    let mut scratch = vec![Complex64::default(); n];
    Transform::for_size(n).scaled_dct_iv(spectrum, &mut scratch, scale, |i, x| out[i] = x);
    out
}

pub(super) struct Fourier {
    roots: Vec<Complex64>,
}

impl Fourier {
    pub(super) fn new(n: usize) -> Self {
        Self {
            roots: (0..n)
                .map(|i| Complex64::from_polar(1., (2. * PI / n as f64) * i as f64))
                .collect(),
        }
    }

    pub(super) fn run(&self, input: &[Complex64], out: &mut [Complex64]) {
        debug_assert_eq!(input.len(), self.roots.len());
        debug_assert_eq!(out.len(), self.roots.len());
        self.fft(input, out, 1);
    }

    /// Unscaled, positive-sign mixed-radix DFT. All supported frame lengths
    /// need only factors of 2, 3 and 5. Recursion writes into disjoint bins.
    fn fft(&self, input: &[Complex64], out: &mut [Complex64], stride: usize) {
        if out.len() == 1 {
            out[0] = input[0];
            return;
        }
        let radix = if out.len().is_multiple_of(2) {
            2
        } else if out.len().is_multiple_of(3) {
            3
        } else {
            5
        };
        let m = out.len() / radix;
        for (r, part) in out.chunks_exact_mut(m).enumerate() {
            self.fft(&input[r * stride..], part, stride * radix);
        }
        for i in 0..m {
            if radix == 2 {
                let even = out[i];
                let odd = out[m + i] * self.roots[i * stride];
                out[i] = even + odd;
                out[m + i] = even - odd;
            } else {
                let mut combined = [Complex64::default(); 5];
                for (k, v) in combined.iter_mut().take(radix).enumerate() {
                    for r in 0..radix {
                        let phase = (i + k * m) * r * stride % self.roots.len();
                        *v += out[i + r * m] * self.roots[phase];
                    }
                }
                for (k, &v) in combined.iter().take(radix).enumerate() {
                    out[i + k * m] = v;
                }
            }
        }
    }
}

fn bessel_i0(x: f64) -> f64 {
    let mut term = 1.;
    let mut total = 1.;
    for k in 1..=64 {
        term *= (x / (2. * f64::from(k))).powi(2);
        total += term;
        if term < total * f64::EPSILON {
            break;
        }
    }
    total
}

#[derive(Clone, Copy)]
pub(super) enum Bank {
    Regular,
    Ssr(Origin),
}

impl Bank {
    pub(super) fn synthesize(
        self,
        ch: &mut ChannelEvidence,
        previous: Option<&Overlap>,
        initial: Option<WindowShape>,
        mode: SynthesisMode,
    ) -> Result<Overlap, DecodeError> {
        let n = ch.spectrum.len();
        let evidence = mode == SynthesisMode::Analyze;
        let (imdct, mut windowed, context) = match self {
            Self::Regular => {
                let (raw, out) = if ch.window_shape == WindowShape::Eld {
                    eld::synthesize(&ch.spectrum, evidence)
                } else {
                    symmetric(
                        &ch.spectrum,
                        Windowing::Standard(ch.window_sequence),
                        left_shape(ch, previous, initial),
                        ch.window_shape,
                    )
                };
                (raw, out, Context::Plain)
            }
            Self::Ssr(origin) => {
                let (raw, out, history) = ssr::synthesize(ch, previous, initial, origin, mode)?;
                (raw, out, Context::Ssr(history))
            }
        };
        if evidence {
            ch.imdct = imdct;
            ch.overlap = previous.map_or_else(|| vec![0.; n], |s| s.samples[..n].to_vec());
        }
        let mut samples = if evidence {
            windowed[n..].to_vec()
        } else {
            windowed.split_off(n)
        };
        // ELD and SSR extend beyond the next block. Keep the prior
        // contributions out of this block's evidence.
        if let Some(previous) = previous {
            for (next, older) in samples.iter_mut().zip(&previous.samples[n..]) {
                *next += older;
            }
        }
        if matches!(self, Self::Ssr(_)) && samples.iter().any(|v| !v.is_finite()) {
            return Err(DecodeError::NonFinite {
                channel: ch.channel,
            });
        }
        ch.windowed = windowed;
        Ok(Overlap {
            tag: ch.tag,
            samples,
            shape: ch.window_shape,
            context,
        })
    }
}

fn left_shape(
    ch: &ChannelEvidence,
    previous: Option<&Overlap>,
    initial: Option<WindowShape>,
) -> WindowShape {
    previous
        .map(|s| s.shape)
        .or(initial)
        .unwrap_or(ch.window_shape)
}

/// The effective pair of ramps is distinct from the on-wire sequence.
/// USAC can signal LONG_START twice, with a short ramp at both ends
/// of the second long transform (ISO/IEC 23003-3:2020, Table 93).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Windowing {
    Standard(WindowSequence),
    StopStart,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowSlope {
    Long,
    Short,
}

impl Windowing {
    pub(super) fn left_slope(self) -> WindowSlope {
        match self {
            Self::StopStart
            | Self::Standard(WindowSequence::LongStop | WindowSequence::EightShort) => {
                WindowSlope::Short
            }
            Self::Standard(WindowSequence::OnlyLong | WindowSequence::LongStart) => {
                WindowSlope::Long
            }
        }
    }

    pub(super) fn right_slope(self) -> WindowSlope {
        match self {
            Self::StopStart
            | Self::Standard(WindowSequence::LongStart | WindowSequence::EightShort) => {
                WindowSlope::Short
            }
            Self::Standard(WindowSequence::OnlyLong | WindowSequence::LongStop) => {
                WindowSlope::Long
            }
        }
    }

    /// Preserve the independent half of the right IMDCT wing before
    /// window selection. For eight short transforms the inner overlaps
    /// are final. Only the last right wing can still change.
    pub(super) fn outgoing_half(self, imdct: &[f32], block: &[f32]) -> Vec<f32> {
        let n = imdct.len() / 2;
        if self == Self::Standard(WindowSequence::EightShort) {
            let ramp = switched_ramp(n);
            let mut half = Vec::with_capacity(n / 2);
            half.extend_from_slice(&block[n..n + ramp.start]);
            let start = imdct.len() - ramp.len();
            half.extend_from_slice(&imdct[start..start + ramp.len() / 2]);
            half
        } else {
            imdct[n..n + n / 2].to_vec()
        }
    }

    /// Support of the outgoing symmetric half, before zero padding.
    pub(super) fn short_tail_len(self, n: usize) -> Option<usize> {
        (self.right_slope() == WindowSlope::Short).then(|| WindowSlope::Short.support(n))
    }
}

impl WindowSlope {
    fn ramp(self, n: usize) -> std::ops::Range<usize> {
        match self {
            Self::Long => 0..n,
            Self::Short => switched_ramp(n),
        }
    }

    pub(super) fn support(self, n: usize) -> usize {
        self.ramp(n).end
    }

    /// Mirror the retained half with the falling slope actually used
    /// at this boundary, including a shortened overlap on recovery.
    pub(super) fn tail_samples(
        self,
        half: &[f32],
        shape: WindowShape,
    ) -> impl Iterator<Item = f32> {
        let n = 2 * half.len();
        let ramp = self.ramp(n);
        let slope = Transform::for_size(ramp.len()).window(shape);
        let flat = ramp.start;
        half.iter()
            .chain(half.iter().rev())
            .copied()
            .zip(
                std::iter::repeat_n(1., flat)
                    .chain(slope.iter().rev().copied())
                    .chain(std::iter::repeat_n(0., flat)),
            )
            .map(|(v, w)| v * w)
    }
}

pub(super) fn symmetric(
    spectrum: &[f32],
    windowing: Windowing,
    previous_shape: WindowShape,
    shape: WindowShape,
) -> (Vec<f32>, Vec<f32>) {
    let n = spectrum.len();
    let ramp = switched_ramp(n);
    let short = ramp.len();
    let inset = ramp.start;
    let mut windowed = vec![0.; 2 * n];
    let mut imdct = vec![0.; 2 * n];
    if matches!(windowing, Windowing::Standard(WindowSequence::EightShort)) {
        let short_plan = Transform::for_size(short);
        let mut scratch = vec![Complex64::default(); short];
        for (i, (spectrum, raw)) in spectrum
            .chunks_exact(short)
            .zip(imdct.chunks_exact_mut(2 * short))
            .enumerate()
        {
            short_plan.inverse(spectrum, raw, &mut scratch);
            let start = inset + i * short;
            let left = if i == 0 { previous_shape } else { shape };
            short_plan.window_short(raw, left, shape, |j, v| windowed[start + j] += v);
        }
    } else {
        let plan = Transform::for_size(n);
        plan.inverse(spectrum, &mut imdct, &mut vec![Complex64::default(); n]);
        window_long(windowing, previous_shape, shape, &mut windowed, |i| {
            imdct[i]
        });
    }
    (imdct, windowed)
}

fn window_long(
    windowing: Windowing,
    previous_shape: WindowShape,
    shape: WindowShape,
    out: &mut [f32],
    signal: impl Fn(usize) -> f32,
) {
    let n = out.len() / 2;
    let ramp = switched_ramp(n);
    let short = ramp.len();
    let inset = ramp.start;
    let plan = Transform::for_size(n);
    let rising = |i: usize, shape, switched| {
        if !switched {
            plan.window(shape)[i]
        } else if i < inset {
            0.
        } else if i < inset + short {
            Transform::for_size(short).window(shape)[i - inset]
        } else {
            1.
        }
    };
    let stop = windowing.left_slope() == WindowSlope::Short;
    let start = windowing.right_slope() == WindowSlope::Short;
    for i in 0..n {
        out[i] = signal(i) * rising(i, previous_shape, stop);
        let j = 2 * n - 1 - i;
        out[j] = signal(j) * rising(i, shape, start);
    }
}

/// The LTP analysis transform uses the current synthesis windows. Folding
/// transposes the two assignments in Transform::inverse. The forward
/// transform uses twice the unscaled cosine sum in signed sample units.
pub(super) fn analyze_prediction(
    ch: &ChannelEvidence,
    previous: &Overlap,
    signal: impl Fn(usize) -> f32,
) -> Vec<f32> {
    let n = ch.spectrum.len();
    let h = n / 2;
    let mut time = vec![0.; 2 * n];
    window_long(
        Windowing::Standard(ch.window_sequence),
        previous.shape,
        ch.window_shape,
        &mut time,
        signal,
    );
    let mut folded = Vec::with_capacity(n);
    for k in 0..n {
        let shifted = if k < h { -time[3 * h + k] } else { time[k - h] };
        folded.push(shifted - time[3 * h - 1 - k]);
    }
    time.truncate(n);
    Transform::for_size(n).scaled_dct_iv(
        &folded,
        &mut vec![Complex64::default(); n],
        2. * PCM_SCALE,
        |k, v| time[k] = v,
    );
    time
}
