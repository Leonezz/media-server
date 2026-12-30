//! Predictive vector coding, ISO/IEC 23003-3:2020 §§7.5.1.4–5 and 7.5.6.
//! The syntax reader resolves ID reuse. Only the synthesis bank has the
//! low QMF samples needed to produce the actual envelope energies.
mod books;

use super::{
    EnvelopeCoding, EnvelopeSource, Grid, Packet,
    qmf::{Bank, Row},
};
use crate::{
    decode::usac::DecodeError,
    sbr::USAC_SLOTS,
    usac_frame::{PvcEnvelope, PvcGrid, PvcMode, SbrSinusoids},
};
use std::{f64::consts::FRAC_PI_2, ops::Range, sync::LazyLock};

const SLOTS: usize = USAC_SLOTS as usize;
const GROUPS: usize = 3;
const LOW_CELLS: usize = 8;
type Low = [f64; GROUPS];

struct Codebook<const N: usize> {
    boundaries: [u8; 2],
    group_size: usize,
    divisors: [f64; GROUPS + 1],
    mix: [[[i8; GROUPS]; N]; 3],
    bias: [[i8; N]; 128],
}

impl<const N: usize> Codebook<N> {
    fn predict(&self, id: u8, low: Low, rate: usize, count: usize) -> Vec<f64> {
        let coefficients = &self.mix[self.boundaries.partition_point(|&edge| edge <= id)];
        let width = self.group_size / rate;
        let mut energy = Vec::with_capacity(count);
        for (i, (&bias, mix)) in self.bias[usize::from(id)]
            .iter()
            .zip(coefficients)
            .enumerate()
        {
            if energy.len() == count {
                break;
            }
            let mut db = f64::from(bias) / self.divisors[GROUPS];
            for k in 0..GROUPS {
                db += f64::from(mix[k]) * low[k] / self.divisors[k];
            }
            // The last group extends through the last active QMF bin.
            let end = if i + 1 == N {
                count
            } else {
                count.min((i + 1) * width)
            };
            energy.resize(end, 10_f64.powf(db / 10.0));
        }
        energy
    }
}

// D.1. A causal, unit-sum square-root cosine window, newest sample first.
fn window<const N: usize>() -> [f64; N] {
    let weights = std::array::from_fn(|i| (FRAC_PI_2 * i as f64 / N as f64).cos().sqrt());
    let sum = weights.iter().sum::<f64>();
    weights.map(|w| w / sum)
}

/// Active PVC energy model. An ordinary band envelope has no model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PvcModel {
    EightGroups,
    SixGroups,
}

impl PvcModel {
    pub fn mode(self) -> PvcMode {
        match self {
            Self::EightGroups => PvcMode::Mode1,
            Self::SixGroups => PvcMode::Mode2,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Plan {
    predictor: PvcModel,
    weights: &'static [f64],
    ids: [u8; SLOTS],
    first: usize,
    pub(super) generation: Range<usize>,
    /// Slot relative to the first prediction, possibly in the next AU.
    pub(super) onset: Option<usize>,
}

/// §§7.5.1.4–5. On successive PVC frames the gap between t_EPVC(0)
/// and t_E(0) uses current predictions on the preceding control grid.
/// QMF row numbers are relative to the current frame.
#[derive(Clone, Copy)]
pub(super) struct Overlap<'a> {
    pub(super) packet: &'a Packet,
    pub(super) slots: usize,
}

impl<'a> Overlap<'a> {
    pub(super) fn new(grid: &Grid, previous: Option<&'a Packet>) -> Option<Self> {
        let slots = grid.pvc()?.generation.start;
        let packet = previous?;
        (slots != 0 && packet.grid.pvc().is_some()).then_some(Self { packet, slots })
    }
}

impl Plan {
    pub(super) fn prepare(
        mode: Option<PvcMode>,
        timing: &PvcGrid,
        envelope: &PvcEnvelope,
        tones: Option<&SbrSinusoids>,
        bank: Bank,
        previous: Option<&Packet>,
        bit: usize,
    ) -> Result<Grid, DecodeError> {
        // Table 103. Switching window or model does not reset the history.
        static W16: LazyLock<[f64; 16]> = LazyLock::new(window);
        static W12: LazyLock<[f64; 12]> = LazyLock::new(window);
        static W4: LazyLock<[f64; 4]> = LazyLock::new(window);
        static W3: LazyLock<[f64; 3]> = LazyLock::new(window);
        let (predictor, weights): (_, &[f64]) = match (mode, envelope.ns_mode) {
            (Some(PvcMode::Mode1), false) => (PvcModel::EightGroups, &*W16),
            (Some(PvcMode::Mode1), true) => (PvcModel::EightGroups, &*W4),
            (Some(PvcMode::Mode2), false) => (PvcModel::SixGroups, &*W12),
            (Some(PvcMode::Mode2), true) => (PvcModel::SixGroups, &*W3),
            _ => return Err(DecodeError::Layout),
        };
        let mut ids = [0; SLOTS];
        for (slot, id) in ids.iter_mut().zip(envelope.ids()) {
            *slot = id.ok_or(DecodeError::MissingHistory { bit })?;
        }
        // t_E follows the preceding trailing border. t_EPVC starts at
        // zero unless conventional SBR already adjusted the leading rows.
        let start = usize::from(timing.start.unwrap_or(0));
        let rate = bank.envelope_rate();
        let generation = start * rate..usize::from(timing.end()) * rate;
        let first = if previous.and_then(|p| p.grid.pvc()).is_some() {
            0
        } else {
            start
        };
        let split = match timing.bs_noise_position {
            0 => SLOTS,
            v => usize::from(v),
        };
        let onset = tones
            .and_then(|t| t.bs_sinusoidal_position)
            .map(usize::from)
            .filter(|&t| t < usize::from(timing.end()))
            .map(|t| t - first);
        Ok(Grid {
            ld: None,
            borders: (first..=SLOTS).map(|t| t * rate).collect(),
            coding: EnvelopeCoding::Pvc(Self {
                predictor,
                weights,
                ids,
                first,
                generation,
                onset,
            }),
            coarse: false,
            attack: None,
            middle: split - first,
        })
    }

    pub(super) fn source(&self, i: usize) -> EnvelopeSource {
        EnvelopeSource::Pvc {
            model: self.predictor,
            id: self.ids[self.first + i],
            smoothing_slots: self.weights.len(),
        }
    }

    pub(super) fn predict(
        &self,
        history: &mut Option<Box<History>>,
        low: &[Row],
        bank: Bank,
        bands: Range<usize>,
        overlap: Option<Overlap<'_>>,
    ) -> Vec<Vec<f64>> {
        let rate = bank.envelope_rate();
        let kx = bands.start;
        let mut energies = Vec::with_capacity(SLOTS - self.first);
        for t in self.first..SLOTS {
            let start = 2 + t * rate;
            let current = grouped(&low[start..start + rate], kx);
            let state = history.get_or_insert_with(|| Box::new(History([current; SLOTS])));
            let smoothed = state.push(current, self.weights);
            let id = self.ids[t];
            // The current vector also supplies the targets on a
            // carried grid. Expand it to the width used by those rows.
            let width = overlap
                .filter(|o| t * rate < o.slots)
                .map_or(bands.len(), |o| o.packet.bands.range().len());
            energies.push(match self.predictor {
                PvcModel::EightGroups => books::MODE_1.predict(id, smoothed, rate, width),
                PvcModel::SixGroups => books::MODE_2.predict(id, smoothed, rate, width),
            });
        }
        energies
    }
}

// §7.5.6.3. A partially negative group has the floor energy, not
// the average of the few bins which happen to be available.
fn grouped(rows: &[Row], kx: usize) -> Low {
    let width = LOW_CELLS / rows.len();
    std::array::from_fn(|i| {
        let power = kx.checked_sub((GROUPS - i) * width).map_or(0., |start| {
            rows.iter()
                .flat_map(|r| &r[start..start + width])
                .map(|z| z.norm_sqr())
                .sum::<f64>()
                / LOW_CELLS as f64
        });
        10. * power.max(0.1).log10()
    })
}

// Always keep the longest history, even for a short smoothing window.
#[derive(Clone)]
pub(super) struct History([Low; SLOTS]);

impl History {
    fn push(&mut self, current: Low, weights: &[f64]) -> Low {
        self.0.rotate_right(1);
        self.0[0] = current;
        std::array::from_fn(|k| self.0.iter().zip(weights).map(|(v, w)| v[k] * w).sum())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::qmf::SILENCE;

    #[test]
    fn grouping_uses_eight_complex_cells_and_floors_incomplete_groups() {
        for rate in [2, 4] {
            let width = LOW_CELLS / rate;
            let kx = GROUPS * width - 1;
            let mut rows = vec![SILENCE; rate];
            for r in &mut rows {
                for z in &mut r[..width - 1] {
                    z.re = 100.;
                }
                for z in &mut r[width - 1..2 * width - 1] {
                    z.re = 3.;
                    z.im = 4.;
                }
            }
            // One complex sample in the last group.
            rows[rate - 1][kx - 1].im = 4.;
            assert_eq!(
                grouped(&rows, kx),
                [-10., 10. * 25_f64.log10(), 10. * 2_f64.log10()]
            );
        }
    }

    #[test]
    fn short_smoothing_does_not_discard_older_log_power() {
        let mut history = History([[0.; GROUPS]; SLOTS]);
        history.push([10., 0., 0.], &window::<3>());
        for _ in 0..14 {
            history.push([0.; GROUPS], &window::<4>());
        }
        let last = history.push([0.; GROUPS], &window::<16>());
        assert!((last[0] - 0.247706670913519).abs() < 1e-12);
        assert_eq!(history.push([0.; GROUPS], &window::<16>()), [0.; GROUPS]);
    }

    #[test]
    fn both_matrix_boundaries_and_the_extended_last_group_use_signed_coefficients() {
        for rate in [2, 4] {
            let signal = [12., 32., -7.];
            for (id, first, last) in [
                (16, -31.984375, -12.5546875),
                (17, 4.3203125, 25.7265625),
                (67, 0.3203125, 16.2265625),
                (68, -5.8359375, 14.5078125),
            ] {
                let y = books::MODE_1.predict(id, signal, rate, 45);
                assert!((10. * y[0].log10() - first).abs() < 1e-12);
                assert!(
                    y[7 * (8 / rate)..]
                        .iter()
                        .all(|v| (10. * v.log10() - last).abs() < 1e-12)
                );
            }
            for (id, first, last) in [
                (15, 33.609375, 19.671875),
                (16, 57.03125, 44.15625),
                (51, 45.03125, 44.15625),
                (52, 33.671875, 12.59375),
            ] {
                let y = books::MODE_2.predict(id, signal, rate, 45);
                assert!((10. * y[0].log10() - first).abs() < 1e-12);
                assert!(
                    y[5 * (12 / rate)..]
                        .iter()
                        .all(|v| (10. * v.log10() - last).abs() < 1e-12)
                );
            }
        }
    }
}
