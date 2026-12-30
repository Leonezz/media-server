//! QMF harmonic transposition (ISO/IEC 23003-3:2020 §7.5.4).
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
const PITCH_UNITS: usize = 12;

/// An in-band grid change needs two successive 32-row analysis blocks.
/// The held block already starts with eight historical rows. Keep only
/// the 24 older rows, and only the populated bands (9 or 12 KiB).
pub(super) struct Prefix(Box<[C]>);

impl Prefix {
    pub(super) fn capture(rows: &[Row], bank: Bank) -> Option<Self> {
        if !matches!(bank, Bank::Standard | Bank::Usac8To3) {
            return None;
        }
        let h = bank.history();
        let width = bank.analysis_bands();
        let mut packed = Vec::with_capacity((rows.len() - 2 * h) * width);
        for row in &rows[h..rows.len() - h] {
            packed.extend_from_slice(&row[..width]);
        }
        Some(Self(packed.into_boxed_slice()))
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
        let transposer = match state {
            Some(old) if old.borders == borders => old,
            _ => {
                let mut fresh = Self::new(bank, borders);
                // Even a change of upper border can move a harmonic
                // product into a different order. Restore the analysis
                // window, then regenerate the held overlap in the new
                // partition using the pitch signalled for that frame.
                if let Some(prefix) = input.prefix {
                    fresh.run(
                        &prefix.expand(bank, &input.low[..history]),
                        history,
                        Operation::Prime { pitch: None },
                    );
                }
                if let Some(previous) = input.previous {
                    let pitch = match previous.bands.patches() {
                        SbrPatches::Harmonic { pitch_in_bins, .. } => *pitch_in_bins,
                        SbrPatches::Conventional(_) => None,
                    };
                    fresh.run(&input.low[history..], history, Operation::Prime { pitch });
                }
                state.insert(Box::new(fresh))
            }
        };
        transposer.run(&input.current[history..], history, operation)
    }

    fn run(&mut self, rows: &[Row], history: usize, operation: Operation) -> Vec<Row> {
        let slots = rows.len();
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
        self.critical.process(rows, |row| gamma.push(*row));
        let mut result = Vec::with_capacity(history + slots + WINDOW - 2);
        result.extend_from_slice(&self.overlap);
        result.resize(self.overlap.len() + slots, SILENCE);
        let orders = [Order::Second, Order::Third, Order::Fourth];
        for (order, pair) in orders.into_iter().zip(self.borders.as_slice().windows(2)) {
            for k in pair[0]..pair[1] {
                let bin = Bin::new(order, usize::from(k), pitch, PITCH_UNITS);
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
        result
    }
}
