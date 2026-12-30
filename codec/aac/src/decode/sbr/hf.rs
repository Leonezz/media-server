//! §4.6.18.6–7. Fit the inverse filter to the source low bands for
//! conventional SBR or to the unadjusted transposed signal for HBE.
//! The envelope adjuster operates on the target high-band grid, with
//! independent noise, tonal and smoothing state per channel.

use std::ops::Range;

use num::complex::Complex64 as C;

use super::{
    EnvelopeCoding, Packet, hbe, pvc,
    qmf::{Bank, Row},
    tables::NOISE,
};
use crate::{
    mpeg4_configuration::sbr_header::SbrPatches, sbr::InverseFilterMode, usac_frame::InterTesMode,
};

fn predictor(low: &[Row], band: usize) -> (C, C) {
    let (mut r01, mut r02, mut r12) = (C::default(), C::default(), C::default());
    let (mut r11, mut r22) = (0., 0.);
    for slice in low.windows(3) {
        let (a, b, c) = (slice[2][band], slice[1][band], slice[0][band]);
        r01 += a * b.conj();
        r02 += a * c.conj();
        r12 += b * c.conj();
        r11 += b.norm_sqr();
        r22 += c.norm_sqr();
    }
    let d = r11 * r22 - r12.norm_sqr() / 1.000001;
    let second = if d == 0. {
        C::default()
    } else {
        (r01 * r12 - r02 * r11) / d
    };
    let first = if r11 == 0. {
        C::default()
    } else {
        -(r01 + second * r12.conj()) / r11
    };
    if first.norm_sqr() >= 16. || second.norm_sqr() >= 16. {
        (C::default(), C::default())
    } else {
        (first, second)
    }
}

// ISO/IEC 23003-3:2020, 7.5.2.2 and Table 117. Fit the low-band
// log-power envelope up to the first master border, before the crossover.
fn pre_gains(rows: &[Row], k0: usize, bank: Bank) -> [f64; 32] {
    // A USAC master border may exceed the analysis bandwidth. These
    // missing bins carry no signal. Keep their neutral 0 dB entries in
    // the k0-point fit instead of treating them as measured amplitudes.
    let mut gains = [0.; 32];
    let levels = &mut gains[..k0.min(bank.analysis_bands())];
    for (band, power) in levels.iter_mut().enumerate() {
        *power = rows.iter().map(|row| row[band].norm_sqr()).sum::<f64>() / rows.len() as f64;
    }
    let peak = levels.iter().copied().fold(0., f64::max);
    if peak == 0. {
        return [1.; 32];
    }
    // Subtracting a common level cancels in the mean minus the fitted
    // envelope. Limit the relative amplitude range to 31 magnitude bits
    // so exact zero and sub-precision FFT residuals have the same weight.
    const MIN_RELATIVE_POWER: f64 = 1. / (1_u64 << 62) as f64;
    for power in &mut *levels {
        *power = 10. * (*power / peak).max(MIN_RELATIVE_POWER).log10();
    }
    // The measured levels above are relative to the peak. Express
    // the unpopulated part of the fit in exactly the same coordinates.
    if k0 > bank.analysis_bands() {
        gains[bank.analysis_bands()..k0].fill(-10. * peak.log10());
    }
    flatten(&mut gains[..k0]);
    gains
}

// Replace each log-power sample by its compensating amplitude factor.
fn flatten(levels: &mut [f64]) {
    if levels.len() < 2 {
        levels.fill(1.);
        return;
    }
    // The constant term is the mean in an orthogonal basis. Centering
    // the frequency indices leaves only three zero-mean terms to fit.
    let n = levels.len() as f64;
    let mean = levels.iter().sum::<f64>() / n;
    // The cubic interpolates every level on grids of up to four points.
    if levels.len() <= 4 {
        for power in levels {
            *power = 10_f64.powf((mean - *power) / 20.);
        }
        return;
    }
    let center = (n - 1.) / 2.;
    let moment = |order| {
        (0..levels.len())
            .map(|k| (k as f64 - center).powi(order))
            .sum::<f64>()
    };
    let second = moment(2);
    let variance = second / n;
    let ratio = moment(4) / second;
    let basis = |k: usize| {
        let x = k as f64 - center;
        [x, x * x - variance, x * (x * x - ratio)]
    };
    let mut dot = [0.; 3];
    let mut norm = [0.; 3];
    for (k, &y) in levels.iter().enumerate() {
        for (i, v) in basis(k).into_iter().enumerate() {
            dot[i] += v * (y - mean);
            norm[i] += v * v;
        }
    }
    let coefficients: [f64; 3] = std::array::from_fn(|i| dot[i] / norm[i]);
    for (k, gain) in levels.iter_mut().enumerate() {
        let deviation = basis(k)
            .into_iter()
            .zip(coefficients)
            .map(|(x, c)| x * c)
            .sum::<f64>();
        *gain = 10_f64.powf(-deviation / 20.);
    }
}

fn chirp(old: InverseFilterMode, mode: InverseFilterMode, previous: f64) -> f64 {
    use InverseFilterMode::*;
    let value = match (old, mode) {
        (Off, Low) | (Low, Off) => 0.6,
        (_, Off) => 0.,
        (_, Low) => 0.75,
        (_, Mid) => 0.9,
        (_, High) => 0.98,
    };
    let weight = if value < previous { 0.75 } else { 0.90625 };
    let smoothed = weight * value + (1. - weight) * previous;
    if smoothed < 1. / 64. { 0. } else { smoothed }
}

#[derive(Clone, Copy, Default)]
struct Level {
    gain: f64,
    noise: f64,
    sine: f64,
}

// ISO/IEC 23003-3 §7.5.1.5 uses m relative to kx in G_Temp.
// Keep the smoothing history in that domain across a PVC overhang,
// where the crossover can move inside a single prediction frame.
type Curve = [Level; 64];

#[derive(Clone, Copy)]
pub(super) struct Input<'a> {
    /// The low frequencies delivered to this output.
    pub low: &'a [Row],
    /// The newest analysis. HBE reads it one frame ahead of delivery.
    pub current: &'a [Row],
}

#[derive(Default, Clone)]
pub(super) struct Adjustment {
    hbe: Option<Box<hbe::Transposer>>,
    bw: [f64; 5],
    noise_index: usize,
    phase: usize,
    tail: Vec<Row>,
    tones: Tones,
    curves: Vec<Curve>,
    pvc: Option<Box<pvc::History>>,
}

impl Adjustment {
    fn prepare(
        &mut self,
        slots: usize,
        packet: &Packet,
        previous: Option<&Packet>,
        frame_index: u64,
    ) {
        let reset = previous.is_none_or(|prev| packet.settings.bands != prev.settings.bands);
        if reset {
            self.noise_index = 0;
            self.curves.clear();
        }
        if previous.is_none() && packet.grid.ld.is_some() {
            // ELD always consumes the full 15 or 16 slots. When a seek
            // starts partway through a configuration, skip the corresponding
            // noise cells and sinusoid phases for its initial frequency grid.
            // A subsequent in-band grid change resets noise normally.
            let rows = (frame_index % NOISE.len() as u64) as usize * slots;
            self.noise_index = rows * packet.bands.range().len() % NOISE.len();
            self.phase = rows % 4;
        }
        for (i, &mode) in packet.invf.iter().enumerate() {
            let old = previous
                .and_then(|p| p.invf.get(i))
                .copied()
                .unwrap_or(InverseFilterMode::Off);
            self.bw[i] = chirp(old, mode, self.bw[i]);
        }
    }

    /// Noise and sinusoid phase advance for each assembled QMF row,
    /// including any look-ahead rows past the trailing frame boundary.
    /// A variable grid can start after row zero or finish after `slots`.
    pub(super) fn advance_predictors(
        &mut self,
        slots: usize,
        packet: &Packet,
        previous: Option<&Packet>,
        frame_index: u64,
    ) {
        self.prepare(slots, packet, previous, frame_index);
        let envelopes = packet.grid.count();
        let rows = packet.grid.borders[envelopes] - packet.grid.borders[0];
        self.noise_index = (self.noise_index + rows * packet.bands.range().len()) % NOISE.len();
        self.phase = (self.phase + rows) & 3;
        self.curves.clear();
        self.tail.clear();
    }

    pub fn process(
        &mut self,
        input: Input<'_>,
        bank: Bank,
        packet: &mut Packet,
        previous: Option<&Packet>,
        frame_index: u64,
    ) -> Vec<Row> {
        let low = input.low;
        let slots = low.len() - bank.history();
        self.prepare(slots, packet, previous, frame_index);
        let mut rows = self.generate(input, bank, packet);
        let generated = packet.grid.generation();
        // A PVC tail has been transposed but has no gain yet. Only
        // another PVC frame supplies predictions before the grid starts.
        let overlap = pvc::Overlap::new(&packet.grid, previous);
        if let Some(lead) = overlap {
            let prefix = &mut rows[..lead.slots];
            prefix.copy_from_slice(&self.tail);
            if packet.grid.pvc().is_none() {
                let kx = lead.packet.bands.range().start;
                for row in prefix {
                    row[kx..].fill(C::default());
                }
            }
        }
        let (onset, previous_attack) = match &packet.grid.coding {
            EnvelopeCoding::Bands(_) => {
                self.pvc = None;
                let attack = previous.is_some_and(|p| p.grid.attack == Some(p.grid.count()));
                (Some(packet.grid.attack.unwrap_or(0)), attack)
            }
            EnvelopeCoding::Pvc(plan) => {
                let bands = packet.bands.range();
                if previous.is_none_or(|p| p.bands.range().start != bands.start) {
                    self.pvc = None;
                }
                packet.energy = plan.predict(&mut self.pvc, low, bank, bands, overlap);
                (plan.onset, false)
            }
        };
        let tones = Tones::new(packet, previous, onset);
        for (i, borders) in packet.grid.borders.windows(2).enumerate() {
            let time = borders[0]..borders[1];
            let attack = packet.grid.attack == Some(i) || (i == 0 && previous_attack);
            let (controls, index, active) =
                if let Some(lead) = overlap.filter(|o| time.start < o.slots) {
                    let count = lead.packet.grid.count();
                    (lead.packet, count - 1, self.tones.at(count + i))
                } else {
                    (&*packet, i, tones.at(i))
                };
            let levels = levels(
                &rows[time.clone()],
                controls,
                index,
                &packet.energy[i],
                active,
                attack,
            );
            let smooth = controls
                .settings
                .extra2
                .is_some_and(|s| !s.bs_smoothing_mode);
            let interval = &mut rows[time];
            let bands = controls.bands.range();
            self.apply_gain_and_noise(interval, &levels, bands.clone(), attack, smooth);
            if let Some(mode) = packet.grid.source(i).inter_tes() {
                inter_tes(interval, bands.clone(), mode);
            }
            self.add_tones(interval, &levels, bands);
        }
        // A conventional predecessor already adjusted its trailing rows.
        if overlap.is_none() {
            rows[..self.tail.len()].copy_from_slice(&self.tail);
        }
        self.tones = tones;
        self.tail = rows[slots..generated.end].to_vec();
        rows
    }

    fn generate(&mut self, input: Input<'_>, bank: Bank, p: &Packet) -> Vec<Row> {
        let low = input.low;
        let mut rows = low[2..].to_vec();
        let bands = p.bands.range();
        for row in &mut rows {
            row[bands.start..].fill(C::default());
        }
        let time = p.grid.generation();
        let frequencies = p.bands.frequencies();
        let filter = |rows: &mut [Row],
                      signal: &[Row],
                      source: usize,
                      k: usize,
                      (a, b): (C, C),
                      gain: f64| {
            let group = frequencies
                .noise_borders()
                .partition_point(|&edge| edge as usize <= k)
                - 1;
            let bw = self.bw[group];
            let (a, b) = (a * bw, b * bw * bw);
            for t in time.clone() {
                let sample =
                    signal[t + 2][source] + a * signal[t + 1][source] + b * signal[t][source];
                rows[t][k] = sample * gain;
            }
        };
        match p.bands.patches() {
            SbrPatches::Conventional(patches) => {
                // An explicit conventional AU can precede a harmonic AU.
                // Advance the vocoder on the same clock with no pitch term.
                if p.lookahead.is_some() && matches!(bank, Bank::Standard | Bank::Usac8To3) {
                    if let Some(borders) = frequencies.harmonic_borders() {
                        hbe::Transposer::advance(
                            &mut self.hbe,
                            bank,
                            borders,
                            hbe::Operation::Prime,
                            low,
                            input.current,
                        );
                    } else {
                        // Do not resume a pre-change vocoder after an
                        // intervening grid with no harmonic partition.
                        self.hbe = None;
                    }
                }
                let gains = p.settings.preprocessing.then(|| {
                    pre_gains(
                        &rows[time.clone()],
                        usize::from(frequencies.master()[0]),
                        bank,
                    )
                });
                let mut predictors = [None; 32];
                for (k, source) in bands.zip(patches.iter().cloned().flatten()) {
                    let coefficients =
                        *predictors[source].get_or_insert_with(|| predictor(low, source));
                    filter(
                        &mut rows,
                        low,
                        source,
                        k,
                        coefficients,
                        gains.as_ref().map_or(1., |g| g[source]),
                    );
                }
            }
            SbrPatches::Harmonic {
                borders,
                pitch_in_bins,
            } => {
                let high = hbe::Transposer::advance(
                    &mut self.hbe,
                    bank,
                    *borders,
                    hbe::Operation::Render {
                        pitch: *pitch_in_bins,
                    },
                    low,
                    input.current,
                );
                for k in bands {
                    filter(&mut rows, &high, k, k, predictor(&high, k), 1.);
                }
            }
        }
        rows
    }

    fn apply_gain_and_noise(
        &mut self,
        rows: &mut [Row],
        levels: &Curve,
        bands: Range<usize>,
        attack: bool,
        smooth: bool,
    ) {
        const WEIGHTS: [f64; 5] = [
            1. / 3.,
            0.30150283239582,
            0.21816949906249,
            0.11516383427084,
            0.03183050093751,
        ];
        if self.curves.is_empty() {
            self.curves.resize(4, *levels);
        }
        for row in rows {
            for (m, k) in bands.clone().enumerate() {
                let Level {
                    mut gain,
                    mut noise,
                    sine,
                } = levels[m];
                if smooth && !attack {
                    gain *= WEIGHTS[0];
                    noise *= WEIGHTS[0];
                    for (prev, &weight) in self.curves.iter().zip(&WEIGHTS[1..]) {
                        gain += weight * prev[m].gain;
                        noise += weight * prev[m].noise;
                    }
                }
                row[k] *= gain;
                self.noise_index = (self.noise_index + 1) % NOISE.len();
                if sine == 0. && !attack {
                    let (re, im) = NOISE[self.noise_index];
                    row[k] += C::new(f64::from(re), f64::from(im)) * (noise / 2147483648.);
                }
            }
            self.curves.rotate_right(1);
            self.curves[0] = *levels;
        }
    }

    fn add_tones(&mut self, rows: &mut [Row], levels: &Curve, bands: Range<usize>) {
        for (m, k) in bands.enumerate() {
            let sine = levels[m].sine;
            if sine == 0. {
                continue;
            }
            let odd = if k % 2 == 0 { 1. } else { -1. };
            for (i, row) in rows.iter_mut().enumerate() {
                match (self.phase + i) & 3 {
                    0 => row[k].re += sine,
                    1 => row[k].im += odd * sine,
                    2 => row[k].re -= sine,
                    _ => row[k].im -= odd * sine,
                }
            }
        }
        self.phase = (self.phase + rows.len()) & 3;
    }
}

// A PVC tone can start in this frame's transposed tail. Keep the
// decision in the previous grid's time domain until those rows play.
#[derive(Clone, Copy, Default)]
struct Tones {
    signalled: u64,
    carried: u64,
    onset: Option<usize>,
}

impl Tones {
    fn new(packet: &Packet, previous: Option<&Packet>, onset: Option<usize>) -> Self {
        let signalled = signalled_tones(packet);
        let carried = if onset != Some(0) && signalled != 0 {
            signalled & previous.map_or(0, signalled_tones)
        } else {
            0
        };
        Self {
            signalled,
            carried,
            onset,
        }
    }

    fn at(self, index: usize) -> u64 {
        if self.onset.is_some_and(|start| index >= start) {
            self.signalled
        } else {
            self.carried
        }
    }
}

// A pointer can defer the attack until after the last envelope. The next
// frame still inherits the transmitted flags, including tones not yet heard.
// Match their absolute QMF centers even if the frequency grid changes.
fn signalled_tones(p: &Packet) -> u64 {
    let mut tones = 0;
    for (range, &active) in p
        .bands
        .frequencies()
        .grid(true)
        .windows(2)
        .zip(&p.harmonics)
    {
        if active {
            let center = (range[0] + range[1]) / 2;
            tones |= 1 << center;
        }
    }
    tones
}

// ISO/IEC 23003-3:2020, 7.6.3. Shape the adjusted signal and noise
// together. The tones are added separately, after energy normalization.
fn inter_tes(rows: &mut [Row], bands: Range<usize>, mode: InterTesMode) {
    const EPSILON: f64 = 1e-6;
    const MIN_GAIN: f64 = 0.2;
    if mode == InterTesMode::Gamma0 || rows.is_empty() {
        return;
    }
    let energy = |samples: &[C]| samples.iter().map(C::norm_sqr).sum::<f64>();
    let low = |row: &Row| energy(&row[..bands.start]);
    let mean = rows.iter().map(low).sum::<f64>() / rows.len() as f64;
    let gamma = f64::from(mode.gamma());
    let mut before = 0.;
    let mut after = 0.;
    for row in rows.iter_mut() {
        let envelope = (low(row) / (mean + EPSILON)).sqrt();
        let gain = (1. + gamma * (envelope - 1.)).max(MIN_GAIN);
        let high = &mut row[bands.clone()];
        let power = energy(high);
        before += power;
        after += gain * gain * power;
        for sample in high {
            *sample *= gain;
        }
    }
    let scale = (before / (after + EPSILON)).sqrt();
    for row in rows {
        for sample in &mut row[bands.clone()] {
            *sample *= scale;
        }
    }
}

fn levels(rows: &[Row], p: &Packet, i: usize, energy: &[f64], tones: u64, attack: bool) -> Curve {
    let mut target = [0.; 64];
    let mut measured = [0.; 64];
    let mut result = [Level::default(); 64];
    let kx = p.bands.range().start;
    for k in p.bands.range() {
        measured[k] = rows.iter().map(|row| row[k].norm_sqr()).sum::<f64>() / rows.len() as f64;
    }
    let noise = p.noise_floor(i);
    let grid = p.bands.frequencies().grid(p.grid.high(i));
    // PVC predicts one target per QMF bin. The transmitted low-resolution
    // grid still governs tone mapping and frequency averaging.
    match p.grid.coding {
        EnvelopeCoding::Bands(_) => {
            for (bounds, &energy) in grid.windows(2).zip(energy) {
                target[bounds[0] as usize..bounds[1] as usize].fill(energy);
            }
        }
        EnvelopeCoding::Pvc(_) => target[p.bands.range()].copy_from_slice(energy),
    }
    for bounds in grid.windows(2) {
        let k = bounds[0] as usize..bounds[1] as usize;
        if p.settings.extra2.is_some_and(|s| !s.bs_interpol_freq) {
            let average = measured[k.clone()].iter().sum::<f64>() / k.len() as f64;
            measured[k.clone()].fill(average);
        }
        let tonal = k.clone().any(|j| tones & (1 << j) != 0);
        for j in k {
            let energy = target[j];
            let q = noise[p
                .bands
                .frequencies()
                .noise_borders()
                .partition_point(|&x| x as usize <= j)
                - 1];
            let signal = energy / (1. + q);
            let residual = signal * q;
            let adjusted = if tonal {
                residual
            } else if attack {
                energy
            } else {
                signal
            };
            result[j - kx] = Level {
                gain: (adjusted / (1. + measured[j])).sqrt(),
                noise: residual.sqrt(),
                sine: if tones & (1 << j) != 0 {
                    signal.sqrt()
                } else {
                    0.
                },
            };
        }
    }
    let setting = p.settings.extra2.map_or(2, |s| s.bs_limiter_gains);
    let ceiling = [0.70795, 1., 1.41254, 1e10][setting as usize];
    for edges in p.bands.limiter_borders().windows(2) {
        let range = edges[0] as usize..edges[1] as usize;
        let power = 1e-12 + target[range.clone()].iter().sum::<f64>();
        let raw = 1e-12 + measured[range.clone()].iter().sum::<f64>();
        let limit = ((power / raw).sqrt() * ceiling).min(1e5);
        let mut delivered = 1e-12;
        for k in range.clone() {
            let v = &mut result[k - kx];
            if v.gain > limit {
                v.noise *= limit / v.gain;
                v.gain = limit;
            }
            delivered += measured[k] * v.gain.powi(2) + v.sine.powi(2);
            if v.sine == 0. && !attack {
                delivered += v.noise.powi(2);
            }
        }
        let boost = (power / delivered).sqrt().min(1.584893192);
        for v in &mut result[range.start - kx..range.end - kx] {
            v.gain *= boost;
            v.noise *= boost;
            v.sine *= boost;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_band_fit_ignores_the_residual_orthogonal_to_a_cubic() {
        // The fourth difference of a cubic is zero. This residual changes
        // the measurements but cannot change the fitted curve.
        let mut levels = [0.; 5];
        let residual = [1., -4., 6., -4., 1.];
        let polynomial = |x: f64| 30. + x - 2. * x * x + x * x * x;
        for (i, level) in levels.iter_mut().enumerate() {
            *level = polynomial(i as f64 - 2.) + residual[i];
        }
        flatten(&mut levels);
        for (i, gain) in levels.into_iter().enumerate() {
            let db = 26. - polynomial(i as f64 - 2.);
            assert!((gain - 10_f64.powf(db / 20.)).abs() < 1e-12);
        }
    }

    #[test]
    fn preprocessing_uses_complex_power_and_stays_finite_on_silence() {
        let mut rows = [[C::default(); 64]; 2];
        assert_eq!(pre_gains(&rows, 32, Bank::Standard), [1.; 32]);
        // Four points interpolate exactly. The large fifth band is outside k0.
        for row in &mut rows {
            row[0] = C::new(3., 4.);
            row[1] = C::new(0., 5.);
            row[2] = C::new(0., 20.);
            row[3] = C::new(20., 0.);
            row[4] = C::new(1000., 0.);
        }
        let gains = pre_gains(&rows, 4, Bank::Standard);
        for (gain, expected) in gains.into_iter().zip([2., 2., 0.5, 0.5]) {
            assert!((gain - expected).abs() < 1e-12);
        }
    }

    #[test]
    fn preprocessing_has_a_continuous_floor_relative_to_the_signal() {
        let mut rows = [[C::default(); 64]; 2];
        for row in &mut rows {
            row[1] = C::new(0.125, 0.);
            row[2] = C::new(0., 0.25);
            row[3] = C::new(0., 0.5);
        }
        let gains = pre_gains(&rows, 4, Bank::Standard);
        assert!(gains[..4].windows(2).all(|pair| pair[0] > pair[1]));
        for row in &mut rows {
            row[0] = C::new(1e-150, 0.);
        }
        assert_eq!(pre_gains(&rows, 4, Bank::Standard), gains);
        for row in &mut rows {
            for sample in &mut row[..4] {
                *sample *= 32768.;
            }
        }
        assert_eq!(pre_gains(&rows, 4, Bank::Standard), gains);
        let mut zero = rows;
        for row in &mut zero {
            row[0] = C::default();
        }
        for bands in 5..=32 {
            let curve = pre_gains(&rows, bands, Bank::Standard);
            assert!(curve[..bands].iter().all(|v| v.is_finite() && *v > 0.));
            assert_eq!(pre_gains(&zero, bands, Bank::Standard), curve);
        }
    }

    #[test]
    fn preprocessing_keeps_the_master_grid_above_the_analysis_bandwidth() {
        // 24 measured bands at 20 dB and a neutral 25th point. Reference
        // values from a direct cubic least-squares fit in monomial form.
        let mut row = [C::new(10., 0.); 64];
        row[24] = C::new(1e6, 0.);
        let curve = pre_gains(&[row], 25, Bank::Usac8To3);
        for (k, expected) in [
            (0, 0.7473159878245553),
            (7, 1.011878119850451),
            (23, 2.0229395533427037),
        ] {
            assert!((curve[k] - expected).abs() < 1e-12);
        }
    }

    #[test]
    fn shaping_clamps_the_quiet_slot_and_preserves_envelope_energy() {
        let mut rows = [[C::new(0., 0.); 64]; 2];
        rows[1][0] = C::new(0., 2.);
        for row in &mut rows {
            row[1] = C::new(3., 4.);
            row[2] = C::new(-4., 3.);
            row[3] = C::new(120., 100.);
        }
        let original = rows;
        inter_tes(&mut rows, 1..3, InterTesMode::Gamma4);
        let loud = 1. + 4. * (2. / (2.0_f64 + 1e-6).sqrt() - 1.);
        let scale = (100. / (50. * (0.04 + loud * loud) + 1e-6)).sqrt();
        for ((row, before), gain) in rows.iter().zip(original).zip([0.2, loud]) {
            assert_eq!(row[0], before[0]);
            assert_eq!(&row[3..], &before[3..]);
            for k in 1..3 {
                assert!((row[k] - before[k] * (gain * scale)).norm() < 1e-12);
            }
        }
        let mut silent = [[C::new(0., 0.); 64]; 2];
        inter_tes(&mut silent, 1..3, InterTesMode::Gamma4);
        assert!(silent.iter().flatten().all(|x| *x == C::default()));
    }
}
