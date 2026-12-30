//! Complex all-pass sections with a real numerator and reversed
//! denominator. The profile selects the delays, taps and energy grid.
use num::complex::Complex64 as C;

#[derive(Clone)]
pub(in crate::decode) struct AllPass<const DELAY: usize, const ORDER: usize> {
    delay: [C; DELAY],
    memory: [C; ORDER],
}

impl<const D: usize, const N: usize> Default for AllPass<D, N> {
    fn default() -> Self {
        Self {
            delay: [C::default(); D],
            memory: [C::default(); N],
        }
    }
}

impl<const D: usize, const N: usize> AllPass<D, N> {
    /// Taps omit the final unit coefficient.
    pub(in crate::decode) fn apply(&mut self, input: C, delay: usize, taps: &[f64]) -> C {
        let held = self.delay[0];
        self.delay.copy_within(1..delay, 0);
        self.delay[delay - 1] = input;
        // Transposed direct form II.
        let output = self.memory[0] + held * taps[0];
        let last = taps.len() - 1;
        for i in 0..last {
            self.memory[i] = self.memory[i + 1] + held * taps[i + 1] - output * taps[last - i];
        }
        self.memory[last] = held - output * taps[0];
        output
    }
}

#[derive(Clone, Copy, Default)]
pub(in crate::decode) struct Power {
    direct: f64,
    diffuse: f64,
}

impl Power {
    pub(in crate::decode) fn gain(&mut self, direct: f64, diffuse: f64, floor: f64) -> f64 {
        const RATIO: f64 = 1.5;
        self.direct = 0.8 * self.direct + 0.2 * direct;
        self.diffuse = 0.8 * self.diffuse + 0.2 * diffuse;
        if self.diffuse > RATIO * self.direct {
            (RATIO * self.direct / (self.diffuse + floor)).sqrt()
        } else if self.direct > RATIO * self.diffuse && self.diffuse + floor > 0. {
            (self.direct / (RATIO * self.diffuse + floor))
                .sqrt()
                .min(2.)
        } else {
            1.
        }
    }
}
