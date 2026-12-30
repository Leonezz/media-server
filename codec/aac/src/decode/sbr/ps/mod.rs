//! Parametric stereo in the complex SBR domain, ISO/IEC 14496-3
//! §§8.4.2, 8.5.2, 8.6.4 and Annex 8.A.

mod books;
mod hybrid;
mod mix;
mod syntax;

use std::{f64::consts::FRAC_PI_4, ops::Range};

use super::{DecodeError, Input};
pub(super) use syntax::read;

#[derive(Debug, Clone, PartialEq)]
pub struct PsEvidence {
    pub bits: Range<usize>,
    pub header: bool,
    pub iid_mode: Option<u8>,
    pub icc_mode: Option<u8>,
    pub envelopes: Vec<PsEnvelope>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PsEnvelope {
    pub slots: Range<usize>,
    /// Inter-channel intensity difference (dB), before mapping to the
    /// synthesis grid. Empty vectors indicate disabled parameters.
    pub iid_db: Vec<f32>,
    /// Inter-channel coherence in [-1, 1].
    pub icc: Vec<f32>,
    /// Inter-channel and overall phase differences in radians.
    pub ipd: Vec<f32>,
    pub opd: Vec<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Header {
    iid: Option<u8>,
    icc: Option<u8>,
    extension: bool,
    wide: bool,
}

impl Header {
    fn intensity(self, index: i8) -> f64 {
        let grid: &[f64] = if self.iid.is_some_and(|mode| mode >= 3) {
            &[
                0., 2., 4., 6., 8., 10., 13., 16., 19., 22., 25., 30., 35., 40., 45., 50.,
            ]
        } else {
            &[0., 2., 4., 7., 10., 14., 18., 25.]
        };
        f64::from(index.signum()) * grid[index.unsigned_abs() as usize]
    }

    fn coherence(index: i8) -> f64 {
        [1., 0.937, 0.84118, 0.60092, 0.36764, 0., -0.589, -1.][index as usize]
    }
}

#[derive(Clone, Debug, Default)]
struct Cues {
    iid: Vec<i8>,
    icc: Vec<i8>,
    ipd: Vec<i8>,
    opd: Vec<i8>,
}

#[derive(Debug)]
pub(in crate::decode::sbr) struct Data {
    bits: Range<usize>,
    header: bool,
    settings: Header,
    ends: Vec<usize>,
    cues: Vec<Cues>,
    held: bool,
}

impl Data {
    pub(super) fn evidence(&self) -> PsEvidence {
        let phase = |&index: &i8| (FRAC_PI_4 * f64::from(index)) as f32;
        let mut start = 0;
        let envelopes = self
            .ends
            .iter()
            .zip(&self.cues)
            .map(|(&end, row)| {
                let slots = start..end;
                start = end;
                PsEnvelope {
                    slots,
                    iid_db: row
                        .iid
                        .iter()
                        .map(|&i| self.settings.intensity(i) as f32)
                        .collect(),
                    icc: row
                        .icc
                        .iter()
                        .map(|&i| Header::coherence(i) as f32)
                        .collect(),
                    ipd: row.ipd.iter().map(phase).collect(),
                    opd: row.opd.iter().map(phase).collect(),
                }
            })
            .collect();
        PsEvidence {
            bits: self.bits.clone(),
            header: self.header,
            iid_mode: self.settings.iid,
            icc_mode: self.settings.icc,
            envelopes,
        }
    }
}
use super::qmf::{Row, SILENCE};
use hybrid::{Band, Delay, Transient};
use mix::{Matrix, Phase};

#[derive(Default, Clone)]
pub(super) struct State {
    past: Vec<Row>,
    delays: Vec<Delay>,
    transients: Vec<Transient>,
    phases: Vec<Phase>,
    previous: Vec<Matrix>,
    pub right: super::qmf::Synthesis,
}

impl State {
    pub fn stereo(&mut self, input: &[Row], data: &Data, upper: usize) -> (Vec<Row>, Vec<Row>) {
        let wide = data.settings.wide;
        let plan = Band::plan(wide);
        let n = if wide { 34 } else { 20 };
        if self.previous.len() != n {
            self.delays = vec![Delay::default(); plan.len()];
            self.transients = vec![Transient::default(); n];
            self.phases = vec![Phase::default(); n];
            self.previous = mix::remap(&self.previous, wide);
        }
        for (band, delay) in plan.iter().zip(&mut self.delays) {
            if band.analysis.source >= upper {
                *delay = Delay::default();
            }
        }
        let slots = input.len() - 6;
        self.past.resize(6, SILENCE);
        self.past.extend_from_slice(input);
        let mut left = vec![SILENCE; slots];
        let mut right = vec![SILENCE; slots];
        let mut start = 0;
        let mut mono = vec![num::complex::Complex64::default(); plan.len()];
        for (i, row) in data.cues.iter().enumerate() {
            let end = data.ends[i];
            let target = if data.held && !row.ipd.is_empty() {
                self.previous.clone()
            } else {
                mix::matrices(data.settings, row, &mut self.phases)
            };
            let range = if i + 1 == data.cues.len() {
                start..slots
            } else {
                start..end
            };
            for t in range {
                let mut energy = [0.; 34];
                for (value, band) in mono.iter_mut().zip(plan) {
                    *value = band.analysis.analyze(&self.past[t..t + 13]);
                    energy[band.parameter] += value.norm_sqr();
                }
                for (power, state) in energy.iter_mut().zip(&mut self.transients) {
                    *power = state.attenuation(*power);
                }
                let fraction = if t >= end || data.held {
                    1.
                } else {
                    (t + 1 - start) as f64 / (end - start) as f64
                };
                for ((&x, band), delay) in mono.iter().zip(plan).zip(&mut self.delays) {
                    let b = band.parameter;
                    let y = band.decorrelate(x, delay) * energy[b];
                    let h: Matrix = std::array::from_fn(|j| {
                        let coeff = self.previous[b][j] * (1. - fraction) + target[b][j] * fraction;
                        if band.conjugate { coeff.conj() } else { coeff }
                    });
                    left[t][band.analysis.source] += h[0] * x + h[2] * y;
                    right[t][band.analysis.source] += h[1] * x + h[3] * y;
                }
            }
            self.previous = target;
            start = end;
        }
        self.past.copy_within(slots..slots + 6, 0);
        self.past.truncate(6);
        (left, right)
    }
}
