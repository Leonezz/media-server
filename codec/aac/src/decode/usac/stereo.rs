//! Joint stereo and placement of TNS, ISO/IEC 23003-3:2020 §§7.7–8.
//! Prediction deltas advance per group. The MDST advances per physical
//! window, including windows sharing a single set of coefficients.
mod mdst;

use super::{Channel, DecodeError, PairHistory, Previous, TransformShape};
use crate::{
    transform::window_groups,
    usac_frame::{
        ComplexPrediction, MidSideGroup, PredictionDelta, PredictionDirection, StereoMask,
        StereoTools,
    },
};

#[derive(Default, Clone, Copy)]
struct Alpha {
    real: i32,
    imaginary: i32,
}

impl Alpha {
    fn update(self, delta: PredictionDelta) -> Option<Self> {
        Some(Self {
            real: self.real.checked_add(delta.hcod_sf_re.into())?,
            imaginary: match delta.hcod_sf_im {
                Some(im) => self.imaginary.checked_add(im.into())?,
                None => 0,
            },
        })
    }
}

/// One entry per prediction band of the most recent group. A selected
/// band with zero coefficients still requires mid/side upmix.
#[derive(Default)]
pub(super) struct Prediction(Vec<Option<Alpha>>);

impl Prediction {
    fn advance(
        &mut self,
        data: &ComplexPrediction,
        deltas: &mut std::slice::Iter<'_, PredictionDelta>,
        max_sfb: u8,
        group: usize,
        bit: usize,
    ) -> Result<(), DecodeError> {
        let mut frequency = Alpha::default();
        for (i, band) in ComplexPrediction::band_starts(max_sfb).enumerate() {
            let reference = if data.delta_code_time == Some(true) {
                self.0[i].unwrap_or_default()
            } else {
                frequency
            };
            self.0[i] = if data
                .selection
                .as_ref()
                .is_some_and(|s| !s[group].cplx_pred_used[i])
            {
                None
            } else {
                let delta = *deltas
                    .next()
                    .expect("one parsed delta per selected prediction band");
                Some(
                    reference
                        .update(delta)
                        .ok_or(DecodeError::PredictionOverflow { bit, group, band })?,
                )
            };
            frequency = self.0[i].unwrap_or_default();
        }
        Ok(())
    }
}

pub(super) fn reconstruct(
    left: &mut Channel<'_>,
    right: &mut Channel<'_>,
    tools: &StereoTools,
    previous: Option<&PairHistory>,
    bit: usize,
) -> Result<Prediction, DecodeError> {
    let on_lr = tools.tns.as_ref().is_some_and(|t| t.tns_on_lr);
    if !on_lr {
        left.filter();
        right.filter();
    }
    let mut prediction = Prediction::default();
    if let Some(window) = &tools.window {
        let max_sfb = left.info.max_sfb.max(right.info.max_sfb);
        match &window.mask {
            // ISO/IEC 23003-3:2020 Table 122 and §7.7.2.3.4. Code 3
            // disables M/S, but only stereoConfigIndex 0 transmits
            // prediction data and performs the complex upmix.
            StereoMask::None | StereoMask::Complex(None) => {}
            StereoMask::All => mid_side(left, right, max_sfb, None),
            StereoMask::PerBand(mask) => mid_side(left, right, max_sfb, Some(mask)),
            StereoMask::Complex(Some(data)) => {
                prediction = predict(left, right, data, max_sfb, previous, bit)?;
            }
        }
    }
    if on_lr {
        left.filter();
        right.filter();
    }
    Ok(prediction)
}

fn mid_side(
    left: &mut Channel<'_>,
    right: &mut Channel<'_>,
    max_sfb: u8,
    mask: Option<&[MidSideGroup]>,
) {
    for (g, windows) in window_groups(left.info.scale_factor_grouping).enumerate() {
        for band in 0..max_sfb {
            if mask.is_some_and(|m| !m[g].ms_used[usize::from(band)]) {
                continue;
            }
            let range = left.band_start(band)..left.band_start(band + 1);
            for w in windows.clone() {
                let base = w * left.lines();
                for offset in range.clone() {
                    let i = base + offset;
                    let (m, s) = (left.values[i], right.values[i]);
                    left.values[i] = m + s;
                    right.values[i] = m - s;
                }
            }
        }
    }
}

fn predict(
    left: &mut Channel<'_>,
    right: &mut Channel<'_>,
    data: &ComplexPrediction,
    max_sfb: u8,
    previous: Option<&PairHistory>,
    bit: usize,
) -> Result<Prediction, DecodeError> {
    let lines = left.lines();
    let offsets: Vec<_> = ComplexPrediction::band_starts(max_sfb)
        .chain([max_sfb])
        .map(|b| left.band_start(b))
        .collect();
    let mut prediction = Prediction(vec![None; offsets.len() - 1]);
    let same_length = previous.filter(|p| p.last_window.iter().all(|w| w.len() == lines));
    if data.delta_code_time == Some(true)
        && let Some(p) = same_length
    {
        for (dst, src) in prediction.0.iter_mut().zip(&p.prediction.0) {
            *dst = *src;
        }
    }
    let sign = match data.pred_dir {
        PredictionDirection::MidToSide => 1.,
        PredictionDirection::SideToMid => -1.,
    };
    let mix = |l: f32, r: f32| 0.5 * (l + sign * r);
    let prior = if data.use_prev_frame == Some(true) {
        let [l, r] = &same_length
            .ok_or(DecodeError::MissingHistory { bit })?
            .last_window;
        Some(
            l.iter()
                .zip(r)
                .map(|(&l, &r)| mix(l, r))
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    let sequence = left.coded_windowing();
    // Before the first pair the stored shape flag for the MDST is zero
    // (sine). The IMDCT separately initializes its left synthesis ramp.
    let initial_shape = match left.previous {
        Previous::Fd(Some(p)) => p.info.window_shape,
        _ => TransformShape::Sine,
    };
    let mut real = data.complex_coef.then(|| vec![0.; left.values.len()]);
    let mut imaginary = vec![0.; lines];
    let mut deltas = data.coefficients.iter();
    for (group, windows) in window_groups(left.info.scale_factor_grouping).enumerate() {
        prediction.advance(data, &mut deltas, max_sfb, group, bit)?;
        for w in windows {
            let start = w * lines;
            let l = &mut left.values[start..start + lines];
            let r = &mut right.values[start..start + lines];
            if let Some(real) = &mut real {
                // Even an unselected band can affect its neighbours.
                let (before, rest) = real.split_at_mut(start);
                let current = &mut rest[..lines];
                for (band, coefficient) in offsets.windows(2).zip(&prediction.0) {
                    for i in band[0]..band[1] {
                        current[i] = if coefficient.is_some() {
                            l[i]
                        } else {
                            mix(l[i], r[i])
                        };
                    }
                }
                let shape = left.info.window_shape;
                let (previous, first) = if w == 0 {
                    (prior.as_deref(), initial_shape)
                } else {
                    (Some(&before[start - lines..]), shape)
                };
                mdst::estimate(current, previous, sequence, first, shape, &mut imaginary);
            }
            for (band, coefficient) in offsets.windows(2).zip(&prediction.0) {
                let Some(alpha) = coefficient else {
                    continue;
                };
                let re = alpha.real as f32 * 0.1;
                let im = alpha.imaginary as f32 * 0.1;
                for i in band[0]..band[1] {
                    let downmix = l[i];
                    let residual = r[i] - re * downmix - im * imaginary[i];
                    l[i] = downmix + residual;
                    r[i] = sign * (downmix - residual);
                }
            }
        }
    }
    Ok(prediction)
}
