//! USAC downmix MDST estimation, ISO/IEC 23003-3:2020 §7.7.2.3.1.
//! The current seven-tap kernel is antisymmetric. The preceding window's
//! kernel is symmetric and contributes with alternating sign.
use super::super::{TransformShape, WindowSequence, Windowing};
use TransformShape::{KaiserBessel as Kbd, Sine};
use WindowSequence::{EightShort, LongStart, LongStop, OnlyLong};
use Windowing::{Standard, StopStart};

/// Table 129, taps at offsets +1, +2, +3 in the input spectrum.
fn current(sequence: Windowing, left: TransformShape, right: TransformShape) -> [f32; 3] {
    match (sequence, left, right) {
        (Standard(OnlyLong | EightShort), Sine, Sine) => [0.5, 0., 0.],
        (Standard(OnlyLong | EightShort), Kbd, Kbd) => [0.581427, 0., 0.091497],
        (Standard(OnlyLong | EightShort), Sine, Kbd) => [0.540714, 0.057238, 0.045748],
        (Standard(OnlyLong | EightShort), Kbd, Sine) => [0.540714, -0.057238, 0.045748],
        (Standard(LongStart), Sine, Sine) => [0.567149, 0.103791, 0.102658],
        (Standard(LongStart), Kbd, Kbd) => [0.608574, 0.047969, 0.150512],
        (Standard(LongStart), Sine, Kbd) => [0.567861, 0.105207, 0.104763],
        (Standard(LongStart), Kbd, Sine) => [0.607863, 0.046553, 0.148406],
        (Standard(LongStop), Sine, Sine) => [0.567149, -0.103791, 0.102658],
        (Standard(LongStop), Kbd, Kbd) => [0.608574, -0.047969, 0.150512],
        (Standard(LongStop), Sine, Kbd) => [0.607863, -0.046553, 0.148406],
        (Standard(LongStop), Kbd, Sine) => [0.567861, -0.105207, 0.104763],
        (StopStart, Sine, Sine) => [0.634298, 0., 0.205316],
        (StopStart, Kbd, Kbd) => [0.635722, 0., 0.209526],
        (StopStart, Sine, Kbd) => [0.635010, 0.001416, 0.207421],
        (StopStart, Kbd, Sine) => [0.635010, -0.001416, 0.207421],
    }
}

/// Table 130, centre tap followed by the three mirrored pairs.
fn preceding(sequence: Windowing, left: TransformShape) -> [f32; 4] {
    #[expect(
        clippy::approx_constant,
        reason = "retain the exact six decimal places of Table 130"
    )]
    const SINE_CENTER: f32 = 0.318310;
    match (sequence, left) {
        (Standard(OnlyLong | EightShort | LongStart), Sine) => {
            [SINE_CENTER, 0.250000, 0.106103, 0.]
        }
        (Standard(OnlyLong | EightShort | LongStart), Kbd) => {
            [0.213077, 0.186579, 0.123714, 0.059509]
        }
        (Standard(LongStop) | StopStart, Sine) => [0.039790, 0.039645, 0.039212, 0.038498],
        (Standard(LongStop) | StopStart, Kbd) => [0.026631, 0.026577, 0.026413, 0.026142],
    }
}

/// §7.7.2.3.1 filterAndAdd repeats the edge sample with the same sign
/// at both ends. The boundary is the full window, even if the last
/// coded band ends earlier.
fn neighbours(i: usize, distance: usize, len: usize) -> (usize, usize) {
    let lo = if i >= distance {
        i - distance
    } else {
        distance - i - 1
    };
    let hi = i + distance;
    (lo, if hi < len { hi } else { 2 * len - hi - 1 })
}

pub(super) fn estimate(
    downmix: &[f32],
    previous: Option<&[f32]>,
    sequence: Windowing,
    left: TransformShape,
    right: TransformShape,
    out: &mut [f32],
) {
    let taps = current(sequence, left, right);
    let [center, a, b, c] = preceding(sequence, left);
    let symmetric = [a, b, c];
    for (i, value) in out.iter_mut().enumerate() {
        let mut now = 0.;
        let mut prior = previous.map_or(0., |p| center * p[i]);
        for (j, tap) in taps.iter().enumerate() {
            let (lo, hi) = neighbours(i, j + 1, downmix.len());
            now += tap * (downmix[hi] - downmix[lo]);
            if let Some(p) = previous {
                prior += symmetric[j] * (p[lo] + p[hi]);
            }
        }
        *value = if i % 2 == 0 { now - prior } else { now + prior };
    }
}
