//! QMF harmonic transposition (ISO/IEC 23003-3:2020 §§7.5.4 and 7.5.5.5).
//! The phase vocoder consumes two regular slots per step. Keep its
//! double-resolution input window, unfinished sums and inverse-filter
//! prefix separate from the envelope-adjusted SBR overlap.
mod products;

use super::{
    BandInput, SbrPatches,
    qmf::{self, Bank, Row, SILENCE, critical::Critical},
};
use crate::mpeg4_configuration::sbr_header::HarmonicBorders;
use num::complex::Complex64 as C;
use products::{Bin, Order};

const WINDOW: usize = 12;
const CENTER: usize = WINDOW / 2;
// Vocoder delay does not double with the frame length in 4:1 mode.
const LOOKAHEAD: usize = 32;
const PITCH_UNITS: usize = 12;

/// To rebuild the preceding 64 vocoder rows after a grid change,
/// the held frame supplies 32 rows plus its history. Retain only
/// the missing rows and only the occupied analysis bands.
pub(super) struct Prefix(Box<[C]>);

impl Prefix {
    pub(super) fn capture(rows: &[Row], bank: Bank) -> Self {
        let width = bank.analysis_bands();
        let older = &rows[rows.len() - LOOKAHEAD..rows.len() - bank.history()];
        let mut packed = Vec::with_capacity(older.len() * width);
        for row in older {
            packed.extend_from_slice(&row[..width]);
        }
        Self(packed.into_boxed_slice())
    }

    fn expand(&self, bank: Bank, tail: &[Row]) -> Vec<Row> {
        let width = bank.analysis_bands();
        let packed_rows = self.0.len() / width;
        let mut rows = vec![SILENCE; packed_rows + tail.len()];
        for (row, band) in rows.iter_mut().zip(self.0.chunks_exact(width)) {
            row[..width].copy_from_slice(band);
        }
        rows[packed_rows..].copy_from_slice(tail);
        rows
    }
}

/// Priming keeps only windows reaching the next frame. Ordinary
/// frames have no pitch. A grid change can replay a pitched frame.
#[derive(Clone, Copy)]
pub(super) enum Operation {
    Prime { pitch: Option<u8> },
    Render { pitch: Option<u8> },
}

#[derive(Clone)]
pub(super) struct Transposer {
    borders: HarmonicBorders,
    critical: Critical,
    gamma: Vec<Row>,
    // Previous unfiltered rows for the predictor, then the overlap-add
    // contributions still awaiting later windows.
    overlap: Vec<Row>,
}

impl Transposer {
    fn new(bank: Bank, borders: HarmonicBorders) -> Self {
        Self {
            borders,
            critical: Critical::new(usize::from(borders.as_slice()[0]), bank),
            gamma: vec![SILENCE; WINDOW],
            overlap: vec![SILENCE; bank.history() + WINDOW - 2],
        }
    }

    pub(super) fn advance(
        state: &mut Option<Box<Self>>,
        bank: Bank,
        borders: HarmonicBorders,
        operation: Operation,
        input: BandInput<'_>,
    ) -> Vec<Row> {
        let history = bank.history();
        // A 32-row frame reads the current analysis. In 4:1 mode pair
        // the second half of the held frame with the first current half.
        let (warm, held) = input.low[history..].split_at(LOOKAHEAD);
        let live = &input.current[history..history + LOOKAHEAD];
        let transposer = match state {
            Some(old) if old.borders == borders => old,
            _ => {
                let mut fresh = Self::new(bank, borders);
                // Even a change of upper border can move a harmonic
                // product into a different order. Restore the analysis
                // window, then regenerate the held overlap in the new
                // partition using the pitch signalled for that frame.
                if let Some(previous) = input.previous {
                    let pitch = match previous.bands.patches() {
                        SbrPatches::Harmonic { pitch_in_bins, .. } => *pitch_in_bins,
                        SbrPatches::Conventional(_) => None,
                    };
                    let preceding = input
                        .prefix
                        .map(|prefix| prefix.expand(bank, &input.low[..history]))
                        .unwrap_or_default();
                    fresh.run([&preceding, warm], bank, Operation::Prime { pitch });
                }
                state.insert(Box::new(fresh))
            }
        };
        transposer.run([held, live], bank, operation)
    }

    fn run(&mut self, parts: [&[Row]; 2], bank: Bank, operation: Operation) -> Vec<Row> {
        let history = bank.history();
        let units = if bank == Bank::Usac4To1 {
            2 * PITCH_UNITS
        } else {
            PITCH_UNITS
        };
        let slots = parts[0].len() + parts[1].len();
        let (pitch, first) = match operation {
            Operation::Render { pitch } => (usize::from(pitch.unwrap_or(0)), 0),
            // Window i ends before history + 2*i + WINDOW. Discard
            // windows falling entirely before the retained prefix.
            Operation::Prime { pitch } => (
                usize::from(pitch.unwrap_or(0)),
                slots.saturating_sub(history + WINDOW - 1).div_ceil(2),
            ),
        };
        let mut gamma = std::mem::take(&mut self.gamma);
        gamma.reserve(slots / 2);
        for rows in parts.into_iter().filter(|v| !v.is_empty()) {
            self.critical.process(rows, |row| gamma.push(*row));
        }
        let mut result = Vec::with_capacity(history + slots + WINDOW - 2);
        result.extend_from_slice(&self.overlap);
        result.resize(self.overlap.len() + slots, SILENCE);
        let orders = [Order::Second, Order::Third, Order::Fourth];
        for (order, pair) in orders.into_iter().zip(self.borders.as_slice().windows(2)) {
            for k in pair[0]..pair[1] {
                let bin = Bin::new(order, usize::from(k), pitch, units);
                for (i, block) in gamma
                    .array_windows::<WINDOW>()
                    .take(slots / 2)
                    .enumerate()
                    .skip(first)
                {
                    let start = history + 2 * i;
                    bin.add(block, &mut result[start..start + WINDOW]);
                }
            }
        }
        gamma.copy_within(slots / 2.., 0);
        gamma.truncate(WINDOW);
        self.gamma = gamma;
        self.overlap.copy_from_slice(&result[slots..]);
        result.truncate(history + slots);
        if matches!(operation, Operation::Render { .. }) {
            repeat_highest(self.borders, &mut result);
        }
        result
    }
}

// §7.5.5.5. Work from the top of the fourth-order patch, preserving
// QMF parity for each run. A short final run may need to end one band
// below the top. Copy before inverse filtering in the target noise band.
fn repeat_highest(borders: HarmonicBorders, rows: &mut [Row]) {
    let [_, _, from, top, rest @ ..] = borders.as_slice() else {
        return;
    };
    let (from, top) = (usize::from(*from), usize::from(*top));
    let mut target = top;
    for &end in rest {
        let end = usize::from(end);
        while target < end {
            // The checked partition guarantees at least two source bands.
            let capacity = top - from - ((target ^ from) & 1);
            let len = (end - target).min(capacity);
            let limit = top - ((top ^ (target + len)) & 1);
            for row in &mut *rows {
                row.copy_within(limit - len..limit, target);
            }
            target += len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpeg4_configuration::sbr_header::{BandMode, BandParameters};

    #[test]
    fn repeated_intervals_match_parity_even_for_partial_runs() {
        let grid = BandMode::Usac4To1
            .derive(
                88_200,
                BandParameters {
                    start: 8,
                    stop: 13,
                    crossover: 0,
                    extra1: Default::default(),
                },
            )
            .unwrap();
        let borders = grid.harmonic_borders().unwrap();
        assert_eq!(borders.as_slice(), &[11, 22, 31, 41, 54, 64]);
        let original: Row = std::array::from_fn(|i| C::new(i as f64, -(i as f64)));
        let mut rows = [original];
        repeat_highest(borders, &mut rows);
        let row = &rows[0];
        assert_eq!(row[..41], original[..41]);
        assert_eq!(row[41..51], original[31..41]);
        assert_eq!(row[51..54], original[37..40]);
        assert_eq!(row[54..63], original[32..41]);
        assert_eq!(row[63], original[39]);
    }
}
