//! ISO/IEC 23003-1 §6.1. Convert one-to-two (OTT) parameters to
//! direct and diffuse coefficients before smoothing and interpolation.
mod decor;
mod usac;

use super::spatial::{SmoothMode, Smoothing};
pub(super) use decor::{AllPass, Power};
pub(super) use usac::State as UsacState;

pub(super) fn downmix_gain(index: u8) -> f64 {
    match index {
        7 => 4.,
        index => (f64::from(index) / 4.).exp2(),
    }
}

/// The low-delay matrix starts at its first target. USAC starts at
/// silence. A transmitted residual configuration also bounds the
/// downmix weight, even if its residual has zero active bands.
#[derive(Clone, Copy)]
pub(super) enum Mixing {
    LowDelay,
    Usac,
    Predictive,
}

#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Matrix {
    pub left: f64,
    pub right: f64,
    pub diffuse: f64,
}

impl Matrix {
    pub(super) fn from_indices(cld: i8, icc: i8, mode: Mixing) -> Self {
        const DB: [f64; 16] = [
            0., 2., 4., 6., 8., 10., 13., 16., 19., 22., 25., 30., 35., 40., 45., 150.,
        ];
        const CORRELATION: [f64; 8] = [1., 0.937, 0.84118, 0.60092, 0.36764, 0., -0.589, -0.99];
        let rho = CORRELATION[icc as usize];
        let db = DB[usize::from(cld.unsigned_abs())] * f64::from(cld.signum());
        let ratio = 10_f64.powf(db / 10.);
        let right = 1. / (1. + ratio);
        let left = ratio * right;
        // Normalize the sum of the correlated components. The diffuse
        // component enters the two outputs with opposite signs.
        let cross = (left * right).sqrt();
        let scale = (1. + 2. * rho * cross).sqrt().recip();
        // ISO/IEC 23003-3 §7.11, prediction without phase rotation.
        // The inverse downmix normalization has a floor of 1/1.2.
        let scale = match mode {
            Mixing::Predictive => scale * (scale / 1.2).max(1.),
            Mixing::LowDelay | Mixing::Usac => scale,
        };
        Self {
            left: (left + rho * cross) * scale,
            right: (right + rho * cross) * scale,
            diffuse: cross * (1. - rho * rho).sqrt() * scale,
        }
    }

    pub(super) fn toward(self, target: Self, alpha: f64) -> Self {
        let mix = |x, y| x + alpha * (y - x);
        Self {
            left: mix(self.left, target.left),
            right: mix(self.right, target.right),
            diffuse: mix(self.diffuse, target.diffuse),
        }
    }
}

/// A variable grid can stop before the last slot. Repeat its last
/// parameters for the remaining interval, including smoothing, without
/// adding a transmitted set to the syntax tree.
pub(super) fn periods(
    ends: impl ExactSizeIterator<Item = usize>,
    slots: usize,
) -> impl Iterator<Item = (usize, std::ops::Range<usize>)> {
    let extension = ends.len().checked_sub(1).map(|last| (last, slots));
    let mut start = 0;
    ends.enumerate()
        .chain(extension)
        .filter_map(move |(set, end)| {
            let range = start..end;
            start = end;
            (!range.is_empty()).then_some((set, range))
        })
}

#[derive(Clone)]
pub(super) struct Mixer {
    mode: Mixing,
    pub previous: Vec<Matrix>,
    pub target: Vec<Matrix>,
    smoothing: Vec<Option<u16>>,
}

impl Mixer {
    pub(super) fn new(count: usize, mode: Mixing) -> Self {
        Self {
            mode,
            previous: Vec::with_capacity(count),
            target: match mode {
                Mixing::LowDelay => Vec::with_capacity(count),
                Mixing::Usac | Mixing::Predictive => vec![Matrix::default(); count],
            },
            smoothing: vec![None; count],
        }
    }

    fn smoothing(&mut self, transmitted: Option<&Smoothing>) {
        let Some(settings) = transmitted else {
            self.smoothing.fill(None);
            return;
        };
        let duration = settings.bs_smooth_time.map(|i| 64_u16 << i);
        match settings.bs_smooth_mode {
            SmoothMode::Previous => {}
            SmoothMode::Off | SmoothMode::All => self.smoothing.fill(duration),
            SmoothMode::Selected => {
                let stride = settings
                    .bs_freq_res_stride_smg
                    .expect("validated smoothing stride");
                for ((range, _), &enabled) in stride
                    .ranges(self.smoothing.len())
                    .zip(&settings.bs_smg_data)
                {
                    self.smoothing[range].fill(if enabled { duration } else { None });
                }
            }
        }
    }

    pub(super) fn prepare(
        &mut self,
        cld: &[i8],
        icc: &[i8],
        smoothing: Option<&Smoothing>,
        slots: usize,
    ) {
        std::mem::swap(&mut self.previous, &mut self.target);
        self.smoothing(smoothing);
        self.target.clear();
        for (i, (&level, &correlation)) in cld.iter().zip(icc).enumerate() {
            let mut matrix = Matrix::from_indices(level, correlation, self.mode);
            if let (Some(old), Some(time)) = (self.previous.get(i), self.smoothing[i]) {
                matrix = old.toward(matrix, slots as f64 / f64::from(time));
            }
            self.target.push(matrix);
        }
        if self.previous.is_empty() {
            self.previous.clone_from(&self.target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::spatial::Stride;

    #[test]
    fn direct_and_diffuse_terms_match_independent_stereo_matrices() {
        // FDK-AAC 2.0.3, MODE_212. Rows are L direct, R direct, L diffuse.
        // A negative direct term and opposite diffuse signs are significant.
        for (cld, icc, left, right, wet) in [
            (-11, 4, 0.01246920, 0.99907833, 0.02904342),
            (-4, 3, 0.28881085, 0.89988774, 0.23107396),
            (0, 7, 0.05000000, 0.05000000, 0.70533681),
            (3, 5, 0.79923993, 0.20075998, 0.40056887),
            (7, 6, 0.97796214, -0.07359804, 0.13815460),
            (10, 1, 0.99824882, 0.05296505, 0.01862829),
        ] {
            let m = Matrix::from_indices(cld, icc, Mixing::LowDelay);
            for (v, reference) in [(m.left, left), (m.right, right), (m.diffuse, wet)] {
                assert!(
                    (v - reference).abs() < 2e-6,
                    "{cld}/{icc}: {v} vs {reference}"
                );
            }
        }
        for cld in -15..=15 {
            for icc in 0..8 {
                let m = Matrix::from_indices(cld, icc, Mixing::LowDelay);
                let energy = m.left * m.left + m.right * m.right + 2. * m.diffuse * m.diffuse;
                assert!((energy - 1.).abs() < 1e-12);
                let swapped = Matrix::from_indices(-cld, icc, Mixing::LowDelay);
                assert!((m.left - swapped.right).abs() < 1e-12);
                assert!((m.diffuse - swapped.diffuse).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn selected_smoothing_distributes_short_groups_at_the_low_end() {
        // SmgData uses the same group-to-band mapping as the parameter vectors.
        let mut mixer = Mixer::new(23, Mixing::LowDelay);
        mixer.smoothing(Some(&Smoothing {
            bs_smooth_mode: SmoothMode::Selected,
            bs_smooth_time: Some(0),
            bs_freq_res_stride_smg: Some(Stride::Five),
            bs_smg_data: vec![true, false, true, false, true],
        }));
        for (band, duration) in mixer.smoothing.iter().enumerate() {
            let selected = matches!(band, 0..=3 | 8..=12 | 18..=22);
            assert_eq!(*duration, selected.then_some(64), "band {band}");
        }
    }

    #[test]
    fn smoothing_reuses_the_band_mask_and_time_until_explicitly_cleared() {
        let mut mixer = Mixer::new(7, Mixing::LowDelay);
        let mut smoothing = Smoothing {
            bs_smooth_mode: SmoothMode::Selected,
            bs_smooth_time: Some(1),
            bs_freq_res_stride_smg: Some(Stride::Five),
            bs_smg_data: vec![true, false],
        };
        mixer.prepare(&[-5; 7], &[3; 7], None, 16);
        let old = mixer.target[0];
        let next = Matrix::from_indices(1, 7, Mixing::LowDelay);
        mixer.prepare(&[1; 7], &[7; 7], Some(&smoothing), 8);
        let first = old.toward(next, 8. / 128.);
        assert_eq!(mixer.target[2].left, first.left);
        assert_eq!(mixer.target[3].left, next.left);
        smoothing.bs_smooth_mode = SmoothMode::Previous;
        smoothing.bs_smooth_time = None;
        smoothing.bs_freq_res_stride_smg = None;
        smoothing.bs_smg_data.clear();
        mixer.prepare(&[1; 7], &[7; 7], Some(&smoothing), 2);
        assert_eq!(
            mixer.target[0].diffuse,
            first.toward(next, 2. / 128.).diffuse
        );
        mixer.prepare(&[1; 7], &[7; 7], None, 8);
        assert_eq!(mixer.target[0].left, next.left);
        mixer.prepare(&[-5; 7], &[3; 7], Some(&smoothing), 8);
        assert_eq!(mixer.target[0].left, old.left);
    }
}
