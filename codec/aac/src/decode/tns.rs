//! TNS reflection coefficients, LPC conversion and directional filtering.
//! ISO/IEC 14496-3 §4.6.9 and ISO/IEC 23003-3:2020 §7.8 share this
//! arithmetic. Syntax, order limits and band ranges are profile-specific.
use super::TnsFilter;
use std::f64::consts::PI;

pub(super) fn reflection(value: i64, resolution: u32) -> f64 {
    let divisor = (1u32 << resolution) as f64 + if value < 0 { 1. } else { -1. };
    (PI * value as f64 / divisor).sin()
}

pub(super) fn lpc(reflections: &[f64]) -> Vec<f32> {
    let mut coefficients = [0.; TnsFilter::MAIN_LONG_ORDER];
    for (i, &k) in reflections.iter().enumerate() {
        let previous = coefficients;
        for j in 0..i {
            coefficients[j] += k * previous[i - j - 1];
        }
        coefficients[i] = k;
    }
    coefficients[..reflections.len()]
        .iter()
        .map(|&v| v as f32)
        .collect()
}

pub(super) fn synthesize(lines: &mut [f32], reverse: bool, coefficients: &[f32]) {
    Tns::Synthesis.apply(lines, reverse, coefficients);
}

#[derive(Clone, Copy)]
enum Tns {
    Analysis,
    Synthesis,
}

impl TnsFilter {
    /// A predicted spectrum passes through the analysis filter before
    /// masking and addition. Synthesis then runs on the combined signal.
    pub(super) fn analyze(&self, spectrum: &mut [f32]) {
        Tns::Analysis.apply(
            &mut spectrum[self.lines.clone()],
            self.reverse,
            &self.coefficients,
        );
    }

    pub(super) fn synthesize(&self, spectrum: &mut [f32]) {
        synthesize(
            &mut spectrum[self.lines.clone()],
            self.reverse,
            &self.coefficients,
        );
    }
}

impl Tns {
    fn apply(self, lines: &mut [f32], reverse: bool, coef: &[f32]) {
        let mut delay = [0f64; TnsFilter::MAIN_LONG_ORDER];
        if coef.is_empty() {
            return;
        }
        for step in 0..lines.len() {
            let index = if reverse {
                lines.len() - step - 1
            } else {
                step
            };
            let input = f64::from(lines[index]);
            let mut value = input;
            for (&a, &prior) in coef.iter().zip(&delay) {
                let term = f64::from(a) * prior;
                match self {
                    Tns::Analysis => value += term,
                    Tns::Synthesis => value -= term,
                }
            }
            delay.copy_within(..coef.len() - 1, 1);
            delay[0] = match self {
                Tns::Analysis => input,
                Tns::Synthesis => value,
            };
            lines[index] = value as f32;
        }
    }
}
