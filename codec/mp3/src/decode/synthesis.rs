//! Hybrid and polyphase synthesis, ISO/IEC 11172-3 §2.4.3.4.10,
//! §2.4.3.2 and Annex A. The only mutable state is per channel.

use std::{array, f64::consts::PI, sync::LazyLock};

use crate::{BlockType, Window};

use super::tables;

#[derive(Clone)]
pub(super) struct Synthesis {
    overlap: [[f64; 18]; 32],
    delay: [[f64; 64]; DELAY_SLOTS],
    head: usize,
}

impl Default for Synthesis {
    fn default() -> Self {
        Self {
            overlap: [[0.0; 18]; 32],
            delay: [[0.0; 64]; DELAY_SLOTS],
            head: 0,
        }
    }
}

// Cosine and sine windows are derived once from the transform definition.
struct Kernels {
    long: [[f64; 18]; 36],
    short: [[f64; 6]; 12],
    windows: [[f64; 36]; 3],
    matrix: [[f64; 32]; 64],
    alias: [(f64, f64); 8],
}

fn inverse<const N: usize, const M: usize>() -> [[f64; N]; M] {
    array::from_fn(|n| {
        array::from_fn(|k| (PI / (4 * N) as f64 * ((2 * n + 1 + N) * (2 * k + 1)) as f64).cos())
    })
}

fn sine(n: usize, length: usize) -> f64 {
    (PI * (n as f64 + 0.5) / length as f64).sin()
}

static KERNELS: LazyLock<Kernels> = LazyLock::new(|| {
    let long = inverse();
    let mut short: [[f64; 6]; 12] = inverse();
    for (n, row) in short.iter_mut().enumerate() {
        for c in row {
            *c *= sine(n, 12);
        }
    }
    let regular = array::from_fn(|n| sine(n, 36));
    let start: [f64; 36] = array::from_fn(|n| match n {
        0..18 => regular[n],
        18..24 => 1.0,
        24..30 => sine(n - 18, 12),
        _ => 0.0,
    });
    let stop = array::from_fn(|n| start[35 - n]);
    let matrix =
        array::from_fn(|i| array::from_fn(|k| (PI / 64.0 * ((16 + i) * (2 * k + 1)) as f64).cos()));
    let alias = [
        -0.6f64, -0.535, -0.33, -0.185, -0.095, -0.041, -0.0142, -0.0037,
    ]
    .map(|c| {
        let cs = (1.0 + c * c).sqrt().recip();
        (cs, c * cs)
    });
    Kernels {
        long,
        short,
        windows: [regular, start, stop],
        matrix,
        alias,
    }
});

#[inline]
fn dot<const N: usize>(row: &[f64; N], input: &[f64; N]) -> f64 {
    row.iter().zip(input).map(|(x, y)| x * y).sum()
}

/// Contributions at the polyphase output, before rounding to f32. The
/// synthesis bank is linear in the decoded lines and the saved state.
#[derive(Clone, PartialEq)]
pub struct GranuleWindow {
    pub current: Box<[f64; Self::SAMPLES]>,
    pub history: Box<[f64; Self::SAMPLES]>,
}

impl std::fmt::Debug for GranuleWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GranuleWindow").finish_non_exhaustive()
    }
}

const DELAY_SLOTS: usize = 16;
const SUBBANDS: usize = 32;

impl GranuleWindow {
    pub const SAMPLES: usize = 18 * SUBBANDS;
    /// A delay slot from the preceding granule can still contain overlap
    /// from two granules ago. The current slot replaces one slot per step.
    pub const TWO_GRANULE_SAMPLES: usize = (DELAY_SLOTS - 1) * SUBBANDS;
}

impl Synthesis {
    /// Evaluate both terms with the same kernel as playback, without
    /// advancing the live cursor or subtracting rounded PCM values.
    pub(super) fn measure(&self, lines: &[f64; 576], window: Window) -> GranuleWindow {
        let mut current = Box::new([0.; GranuleWindow::SAMPLES]);
        let mut history = Box::new([0.; GranuleWindow::SAMPLES]);
        let mut isolated = *lines;
        Self::default().render(&mut isolated, window, |i, x| current[i] = x);
        self.clone()
            .render(&mut [0.; GranuleWindow::SAMPLES], window, |i, x| {
                history[i] = x
            });
        GranuleWindow { current, history }
    }

    pub(super) fn render(
        &mut self,
        lines: &mut [f64; 576],
        window: Window,
        mut emit: impl FnMut(usize, f64),
    ) {
        let kernels = &*KERNELS;
        let (long_count, shape) = match window {
            Window::Long { .. } => (32, 0),
            Window::Switched {
                block_type: BlockType::Start,
                ..
            } => (32, 1),
            Window::Switched {
                block_type: BlockType::Stop,
                ..
            } => (32, 2),
            Window::Switched {
                mixed_block_flag: false,
                ..
            } => (0, 0),
            Window::Switched { .. } => (2, 0),
        };
        // Alias cancellation only crosses boundaries between long transforms.
        for sb in 1..long_count {
            for (i, &(cs, ca)) in kernels.alias.iter().enumerate() {
                let low = 18 * sb - 1 - i;
                let high = 18 * sb + i;
                let (a, b) = (lines[low], lines[high]);
                lines[low] = a * cs - b * ca;
                lines[high] = b * cs + a * ca;
            }
        }
        let mut slots = [[0.0; 32]; 18];
        for (sb, subband) in lines.as_chunks::<18>().0.iter().enumerate() {
            let mut time = [0.0; 36];
            if subband.iter().any(|&v| v != 0.0) {
                if sb < long_count {
                    for (n, x) in time.iter_mut().enumerate() {
                        *x = dot(&kernels.long[n], subband) * kernels.windows[shape][n];
                    }
                } else {
                    for w in 0..3 {
                        let input = array::from_fn(|i| subband[3 * i + w]);
                        for (n, row) in kernels.short.iter().enumerate() {
                            time[6 + 6 * w + n] += dot(row, &input);
                        }
                    }
                }
            }
            for n in 0..18 {
                let x = time[n] + self.overlap[sb][n];
                slots[n][sb] = if n & sb & 1 == 1 { -x } else { x };
                self.overlap[sb][n] = time[18 + n];
            }
        }
        for (t, slot) in slots.iter().enumerate() {
            self.head = (self.head + DELAY_SLOTS - 1) % DELAY_SLOTS;
            let newest = &mut self.delay[self.head];
            for (v, row) in newest.iter_mut().zip(&kernels.matrix) {
                *v = dot(row, slot);
            }
            // The 512-entry U vector alternates the first and second
            // halves of successive 64-value matrix outputs.
            let mut pcm = [0.0; 32];
            for age in 0..DELAY_SLOTS {
                let v = &self.delay[(self.head + age) % DELAY_SLOTS];
                for (i, sum) in pcm.iter_mut().enumerate() {
                    *sum += v[32 * (age % 2) + i] * tables::window(32 * age + i);
                }
            }
            for (i, &x) in pcm.iter().enumerate() {
                emit(SUBBANDS * t + i, x);
            }
        }
    }
}
