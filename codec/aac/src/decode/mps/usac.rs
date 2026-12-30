//! USAC 2-1-2 after mono eSBR (ISO/IEC 23003-3:2020 §7.11).
//! Each spatial element owns one hybrid delay, one diffuse path and
//! one interpolator. The caller holds both QMF synthesis banks.
use super::{AllPass, Mixer, Mixing, Power, downmix_gain, periods};
use crate::{
    decode::{
        qmf::{self, Row, SILENCE, hybrid},
        usac::DecodeError,
    },
    mpeg4_configuration::usac_specific_config::{Decorrelation, Mps212Config, MpsResolution},
    usac_frame::Mps212Data,
};
use num::complex::Complex64 as C;
use std::sync::OnceLock;

const LOW: usize = 3;
const SPLIT: usize = 10;
const BANDS: usize = qmf::BANDS + SPLIT - LOW;
const DELAY: usize = 6;
const ENERGY_BANDS: usize = 28;
type Hybrid = [C; BANDS];

/// ISO/IEC 23003-1 §6.1, 71 hybrid bins. The first two bins are
/// negative frequencies, so the finest grids wrap band 1 around 0.
fn grid(resolution: MpsResolution) -> [usize; BANDS] {
    use MpsResolution::*;
    let ends: &[usize] = match resolution {
        Bands4 => &[8, 13, 30],
        Bands5 => &[6, 10, 16, 30],
        Bands7 => &[6, 8, 11, 15, 21, 30],
        Bands10 => &[4, 6, 8, 10, 12, 14, 16, 21, 30],
        Bands14 => &[4, 6, 7, 8, 10, 11, 13, 15, 18, 21, 25, 30, 42],
        Bands20 => &[
            2, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 21, 25, 30, 42,
        ],
        Bands28 => &[
            2, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 21, 23, 25, 27, 30, 33,
            37, 42, 48, 55,
        ],
    };
    let mut bands = std::array::from_fn(|k| ends.partition_point(|&end| k >= end));
    bands.swap(0, 2);
    bands
}

// libxaac 2fbadd5, USAC decorrelation impulse responses before
// power adjustment. Solve y * reverse(B) = B after the pure delay,
// with last tap 1. Round the other taps to six decimal places.
const LONG: &[f64] = &[
    0.089800, 0.128058, -0.356362, 0.122672, 0.033343, 0.000599, -0.115077, -0.173641, -0.256828,
    -0.314818,
];
const MEDIUM: &[f64] = &[
    -0.122100, -0.016264, 0.045768, 0.064218, -0.126111, 0.123204, -0.088940, -0.287137,
];
const SHORT: &[f64] = &[0.035700, -0.032633, 0.129403];
const HIGH: &[f64] = &[-0.013000, 0.034742];

#[derive(Clone)]
struct Diffuse {
    filters: Vec<AllPass<11, 10>>,
    power: [Power; ENERGY_BANDS],
}

impl Diffuse {
    fn process(&mut self, input: &Hybrid, mode: Decorrelation) -> Hybrid {
        // The energy grid is independent of the transmitted resolution.
        static ENERGY: OnceLock<[usize; BANDS]> = OnceLock::new();
        let bands = ENERGY.get_or_init(|| grid(MpsResolution::Bands28));
        let [a, b, c] = match mode {
            Decorrelation::Mode0 => [8, 21, 30],
            Decorrelation::Mode1 => [8, 56, BANDS],
            Decorrelation::Mode2 => [0, 21, BANDS],
        };
        let mut direct = [0.; ENERGY_BANDS];
        let mut diffuse = [0.; ENERGY_BANDS];
        let mut output = std::array::from_fn(|k| {
            let (delay, taps) = if k < a {
                (11, LONG)
            } else if k < b {
                (10, MEDIUM)
            } else if k < c {
                (5, SHORT)
            } else {
                (2, HIGH)
            };
            let value = self.filters[k].apply(input[k], delay, taps);
            direct[bands[k]] += input[k].norm_sqr();
            diffuse[bands[k]] += value.norm_sqr();
            value
        });
        // QMF analysis uses signed 16-bit sample units.
        const FLOOR: f64 = 1e-9 * 32768. * 32768.;
        let gains: [f64; ENERGY_BANDS] =
            std::array::from_fn(|i| self.power[i].gain(direct[i], diffuse[i], FLOOR));
        for (value, &band) in output.iter_mut().zip(bands) {
            *value *= gains[band];
        }
        output
    }
}

#[derive(Clone)]
pub(in crate::decode) struct State {
    mixer: Mixer,
    diffuse: Diffuse,
    past: Vec<[C; LOW]>,
}

impl State {
    pub(in crate::decode) fn new(config: &Mps212Config) -> Self {
        let mode = if config.residual.is_some() {
            Mixing::Predictive
        } else {
            Mixing::Usac
        };
        Self {
            mixer: Mixer::new(config.bs_freq_res.bands() as usize, mode),
            diffuse: Diffuse {
                filters: vec![AllPass::default(); BANDS],
                power: [Power::default(); ENERGY_BANDS],
            },
            past: vec![[C::default(); LOW]; DELAY],
        }
    }

    pub(in crate::decode) fn stereo(
        &mut self,
        config: &Mps212Config,
        data: &Mps212Data,
        rows: &[Row],
        slots: usize,
    ) -> Result<[Vec<Row>; 2], DecodeError> {
        static ANALYSIS: OnceLock<[hybrid::Band; SPLIT]> = OnceLock::new();
        let analysis =
            ANALYSIS.get_or_init(|| std::array::from_fn(|k| hybrid::Band::new(false, k)));
        let mapping = grid(config.bs_freq_res);
        let gain = downmix_gain(config.bs_fixed_gain_dmx);
        // The QMF analysis prefix already delays the upper bands by
        // six slots. Only the three split bands need the future rows.
        let input = rows.get(..slots + DELAY).ok_or(DecodeError::Layout)?;
        self.past
            .extend(input.iter().map(|r| std::array::from_fn(|i| r[i])));
        let mut left = vec![SILENCE; slots];
        let mut right = vec![SILENCE; slots];
        let ends = data
            .framing
            .bs_param_slot
            .iter()
            .map(|&slot| usize::from(slot) + 1);
        for (set, range) in periods(ends, slots) {
            let start = range.start;
            let period = range.len();
            let missing = || DecodeError::MissingHistory {
                bit: data.bits.start,
            };
            let cld = data.cld.indices[set].values().ok_or_else(missing)?;
            let icc = data.icc.indices[set].values().ok_or_else(missing)?;
            self.mixer
                .prepare(cld, icc, data.smoothing.get(set), period);
            for t in range {
                let low = &self.past[t..t + 2 * DELAY + 1];
                let direct: Hybrid = std::array::from_fn(|k| {
                    if k < SPLIT {
                        analysis[k].analyze(low) * gain
                    } else {
                        rows[t][k - SPLIT + LOW] * gain
                    }
                });
                let diffuse = self.diffuse.process(&direct, config.bs_decorr_config);
                let alpha = (t + 1 - start) as f64 / period as f64;
                for (k, &b) in mapping.iter().enumerate() {
                    let m = self.mixer.previous[b].toward(self.mixer.target[b], alpha);
                    let q = if k < SPLIT {
                        analysis[k].source
                    } else {
                        k - SPLIT + LOW
                    };
                    let wet = diffuse[k] * m.diffuse;
                    left[t][q] += direct[k] * m.left + wet;
                    right[t][q] += direct[k] * m.right - wet;
                }
            }
        }
        self.past.copy_within(slots..slots + DELAY, 0);
        self.past.truncate(DELAY);
        Ok([left, right])
    }
}
