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
        debug_assert!(slots >= self.overlap.len());
        debug_assert!(parts.iter().all(|part| part.len().is_multiple_of(2)));
        debug_assert!(history.is_multiple_of(2));
        // The retained tail starts at slots. The earliest two-slot
        // window that reaches it starts WINDOW - 2 rows before it.
        // Priming has no consumer for any earlier output.
        let (pitch, offset) = match operation {
            Operation::Render { pitch } => (pitch, 0),
            Operation::Prime { pitch } => (pitch, slots - (WINDOW - 2)),
        };
        let pitch = usize::from(pitch.unwrap_or(0));
        let first = offset.saturating_sub(history) / 2;
        let mut gamma = std::mem::take(&mut self.gamma);
        gamma.reserve(slots / 2);
        for rows in parts.into_iter().filter(|v| !v.is_empty()) {
            self.critical.process(rows, |row| gamma.push(*row));
        }
        let tail = slots - offset;
        let mut result = Vec::with_capacity(tail + self.overlap.len());
        if offset == 0 {
            result.extend_from_slice(&self.overlap);
        }
        result.resize(tail + self.overlap.len(), SILENCE);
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
                    let start = history + 2 * i - offset;
                    bin.add(block, &mut result[start..start + WINDOW]);
                }
            }
        }
        gamma.copy_within(slots / 2.., 0);
        gamma.truncate(WINDOW);
        self.gamma = gamma;
        self.overlap.copy_from_slice(&result[tail..]);
        if matches!(operation, Operation::Prime { .. }) {
            return Vec::new();
        }
        result.truncate(history + slots);
        result
    }
}

// §7.5.5.5. Repeat the fourth-order patch by reference, preserving
// parity. Each target still uses its own noise-band filter strength.
pub(super) fn sources(borders: HarmonicBorders) -> [usize; qmf::BANDS] {
    let mut map = std::array::from_fn(|i| i);
    let [_, _, from, top, rest @ ..] = borders.as_slice() else {
        return map;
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
            map.copy_within(limit - len..limit, target);
            target += len;
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpeg4_configuration::sbr_header::{BandMode, BandParameters};

    #[test]
    fn priming_retains_exactly_the_same_signal_as_rendering() {
        for (bank, mode, rate, start, stop) in [
            (Bank::Standard, BandMode::Usac, 48_000, 5, 9),
            (Bank::Usac8To3, BandMode::Usac, 48_000, 9, 6),
            (Bank::Usac4To1, BandMode::Usac4To1, 88_200, 8, 13),
            (Bank::Usac4To1, BandMode::Usac4To1, 48_000, 11, 13),
            (Bank::Usac4To1, BandMode::Usac4To1, 96_000, 12, 13),
        ] {
            let grid = mode
                .derive(
                    rate,
                    BandParameters {
                        start,
                        stop,
                        crossover: 0,
                        extra1: Default::default(),
                    },
                )
                .unwrap();
            let mut full = Transposer::new(bank, grid.harmonic_borders().unwrap());
            let mut prime = full.clone();
            let count = if bank == Bank::Usac4To1 {
                2 * LOOKAHEAD
            } else {
                LOOKAHEAD
            };
            let mut input = vec![SILENCE; count];
            for (i, row) in input.iter_mut().enumerate() {
                for (k, v) in row[..bank.analysis_bands()].iter_mut().enumerate() {
                    *v = C::from_polar(1., ((i + 1) * (k + 1)) as f64);
                }
            }
            let (held, live) = input.split_at(count - LOOKAHEAD);
            // A cold grid change can prime from a single half frame.
            // Pitch 29 also triggers cross-products in 4:1 mode.
            for (prior, pitch) in [(&held[..0], None), (held, Some(29)), (held, None)] {
                full.run([prior, live], bank, Operation::Render { pitch });
                assert!(
                    prime
                        .run([prior, live], bank, Operation::Prime { pitch })
                        .is_empty()
                );
                assert_eq!(prime.overlap, full.overlap);
                assert_eq!(prime.gamma, full.gamma);
            }
            let render = Operation::Render { pitch: Some(7) };
            let next = prime.run([held, live], bank, render);
            assert_eq!(next, full.run([held, live], bank, render));
            assert!(next.iter().any(|row| *row != SILENCE));
        }
    }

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
        // libxaac and FDK with source bins numbered by their index.
        let map = sources(borders);
        assert_eq!(map[..41], std::array::from_fn::<_, 41, _>(|i| i));
        assert_eq!(map[41..51], [31, 32, 33, 34, 35, 36, 37, 38, 39, 40]);
        assert_eq!(map[51..54], [37, 38, 39]);
        assert_eq!(map[54..63], [32, 33, 34, 35, 36, 37, 38, 39, 40]);
        assert_eq!(map[63], 39);
    }
}
