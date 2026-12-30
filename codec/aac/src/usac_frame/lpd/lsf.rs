//! Inverse quantization of USAC line spectral frequencies, ISO/IEC
//! 23003-3:2020 §§7.13.6–7.13.8. No synthesis or output-clock scaling.
mod book;
mod prediction;
pub use prediction::LpCoefficients;

use super::{AvqIndex, LpcFilter, LpcMode, LpcSet};

const ORDER: usize = 16;
const BOUNDARIES: usize = 5;
const NYQUIST_HZ: f32 = 6_400.0;
const MIN_GAP_HZ: f32 = 50.0;
const WEIGHT_DIVISOR: f32 = 400.0;

/// Sixteen ordered frequencies in the 12.8 kHz reference domain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineSpectrum([f32; ORDER]);

impl LineSpectrum {
    #[cfg(feature = "decode")]
    pub(crate) const ORDER: usize = ORDER;

    pub fn hz(&self) -> &[f32; ORDER] {
        &self.0
    }

    fn mean(self, other: Self) -> Self {
        Self(std::array::from_fn(|i| (self.0[i] + other.0[i]) * 0.5))
    }

    fn refine(self, indices: &[AvqIndex; 2], factor: f32) -> Self {
        // Both distances refer to the unmodified first-stage approximation,
        // including across the boundary between the RE8 subvectors.
        let [left, right] = indices;
        let residual = left.coefficients().into_iter().chain(right.coefficients());
        let mut result = [0.0; ORDER];
        for (i, component) in residual.enumerate() {
            let before = if i == 0 { 0.0 } else { self.0[i - 1] };
            let after = self.0.get(i + 1).copied().unwrap_or(NYQUIST_HZ);
            let gap = ((self.0[i] - before) * (after - self.0[i])).sqrt();
            let delta = component as f32 * (factor * gap / WEIGHT_DIVISOR);
            result[i] = self.0[i] + delta;
        }
        Self(result).ordered()
    }

    fn ordered(mut self) -> Self {
        let mut lower = MIN_GAP_HZ;
        for hz in &mut self.0 {
            *hz = hz.max(lower);
            lower = *hz + MIN_GAP_HZ;
        }
        // The reverse pass also repairs a forward addition rounded down
        // across a power of two, even if the final line is below Nyquist.
        let mut upper = NYQUIST_HZ - MIN_GAP_HZ;
        for hz in self.0.iter_mut().rev() {
            *hz = hz.min(upper);
            upper = *hz - MIN_GAP_HZ;
        }
        self
    }

    pub(super) fn absolute(filter: &LpcFilter) -> Option<Self> {
        let index = filter.lpc_first_approximation_index?;
        let first = Self(book::ABSOLUTE[usize::from(index)]);
        Some(first.refine(filter.code_book_indices.as_ref()?, 60.0))
    }
}

/// A long TCX block can span a boundary with no filter. Missing history
/// instead affects LPC0 and, only in interpolation mode, LPC1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LpcBoundary {
    Omitted,
    MissingPrevious,
    Available(LineSpectrum),
}

/// Filter positions in time order. LPC0 may come from the preceding LPC4.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LpcSpectra([LpcBoundary; BOUNDARIES]);

impl LpcSpectra {
    pub fn get(&self, set: LpcSet) -> LpcBoundary {
        self.0[set as usize]
    }

    pub(super) fn new(previous: Option<LineSpectrum>) -> Self {
        let mut sets = [LpcBoundary::Omitted; BOUNDARIES];
        sets[LpcSet::Lpc0 as usize] =
            previous.map_or(LpcBoundary::MissingPrevious, LpcBoundary::Available);
        Self(sets)
    }

    // The parser owns the set ordering and valid mode combinations.
    pub(super) fn push(&mut self, filter: &LpcFilter) -> Option<LineSpectrum> {
        let value = self.reconstruct(filter);
        self.0[filter.set as usize] =
            value.map_or(LpcBoundary::MissingPrevious, LpcBoundary::Available);
        value
    }

    fn reconstruct(&self, filter: &LpcFilter) -> Option<LineSpectrum> {
        use LpcMode::*;
        use LpcSet::*;
        let at = |set| match self.get(set) {
            LpcBoundary::Available(spectrum) => Some(spectrum),
            _ => None,
        };
        // First-stage predictor and normalization factor W (§7.13.7.4).
        let (first, factor) = match (filter.set, filter.mode) {
            (_, Absolute) => return LineSpectrum::absolute(filter),
            (Lpc0 | Lpc2, Relative1) => (at(Lpc4)?, 63.0),
            (Lpc1, Relative1) => return Some(at(Lpc0)?.mean(at(Lpc2)?).ordered()),
            (Lpc1 | Lpc3, Relative2) => (at(Lpc2)?, 64.0),
            (Lpc3, Relative1) => (at(Lpc2)?.mean(at(Lpc4)?), 65.0),
            (Lpc3, Relative3) => (at(Lpc4)?, 64.0),
            _ => return None,
        };
        Some(first.refine(filter.code_book_indices.as_ref()?, factor))
    }
}
