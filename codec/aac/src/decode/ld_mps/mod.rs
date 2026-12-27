//! Low-delay MPEG Surround stereo (ISO/IEC 23003-2 Annex B).
//! One coded ELD channel feeds two independent synthesis banks. No
//! hybrid delay is inserted between the QMF input and the OTT matrix.
mod decor;
mod matrix;

use super::{DecodeError, ExtensionPayload, SynthesisMode, qmf, spatial};
use crate::{
    mpeg4_configuration::eld_specific_config::SpatialResolution, raw_data_block::low_delay::Spatial,
};
use decor::Decorrelator;
use matrix::Mixer;
use spatial::{DataMode, Smoothing};
use std::ops::Range;
use yams_diagnostics::{Diagnostic, Reason, reason};

/// A present core channel is never sufficient to synthesize an LD-MPS frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SpatialError {
    #[error("the configured 2-1-2 frame is absent")]
    MissingFrame,
    #[error("multiple spatial frames in one block at bit {bit}")]
    MultipleFrames { bit: usize },
    #[error("fragmented spatial data or a configuration change at bit {bit}")]
    UnsupportedPayload { bit: usize },
    #[error("missing spatial predictor for parameter set {set} at extension bit {bit}")]
    MissingReference { bit: usize, set: usize },
    #[error("incomplete spatial smoothing at bit {bit}")]
    IncompleteSmoothing { bit: usize },
    #[error("the ELD downmix does not supply the configured spatial slots")]
    Downmix,
}

impl Diagnostic for SpatialError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::MissingFrame => reason!("aac.ld_mps_missing_frame"),
            Self::MultipleFrames { bit } => reason!("aac.ld_mps_multiple_frames", bit),
            Self::UnsupportedPayload { bit } => reason!("aac.ld_mps_payload", bit),
            Self::MissingReference { bit, set } => reason!("aac.ld_mps_reference", bit, set),
            Self::IncompleteSmoothing { bit } => reason!("aac.ld_mps_smoothing", bit),
            Self::Downmix => reason!("aac.ld_mps_downmix"),
        })
    }
}

/// Synthesis decisions do not alter the raw syntax tree or its diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpatialReconstruction {
    Complete,
    /// Both spatial vectors ended exactly at the payload boundary.
    /// The incomplete suffix is not a transmitted smoothing mode.
    Unsmoothed {
        set: usize,
    },
    /// An independent first set holds CLD without a predecessor. Start
    /// with equal levels for rendering only and retain the missing index.
    InitialBalance,
}

/// Upper QMF band boundaries per parameter resolution. A 32-band bank
/// uses the same mapping up to its Nyquist limit.
fn bands(resolution: SpatialResolution, width: usize) -> impl Iterator<Item = Range<usize>> {
    use SpatialResolution::*;
    let ends: &[usize] = match resolution {
        Bands23 => &[
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14, 16, 18, 20, 23, 26, 30, 35, 41, 48, 64,
        ],
        Bands15 => &[1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 14, 18, 23, 35, 64],
        Bands12 => &[1, 2, 3, 4, 6, 8, 11, 14, 18, 23, 35, 64],
        Bands9 => &[1, 2, 3, 5, 7, 9, 14, 23, 64],
        Bands7 => &[1, 2, 4, 8, 14, 23, 64],
        Bands5 => &[1, 3, 9, 23, 64],
        Bands4 => &[2, 6, 23, 64],
    };
    ends.iter().scan(0, move |previous, &upper| {
        let end = upper.min(width);
        Some(std::mem::replace(previous, end)..end)
    })
}

struct Parameters<'a> {
    end: usize,
    cld: &'a [i8],
    icc: &'a [i8],
    smoothing: Option<&'a Smoothing>,
}

pub(super) struct Plan<'a> {
    config: Spatial,
    width: usize,
    sets: Vec<Parameters<'a>>,
    extensions: &'a [ExtensionPayload],
    pub(super) reconstruction: SpatialReconstruction,
}

pub(super) enum Downmix<'a> {
    Core(&'a [f32]),
    Replicated(Vec<qmf::Row>),
}

pub(super) struct State {
    pub(super) history: spatial::History,
    filters: Filters,
}

#[derive(Clone)]
struct Filters {
    analysis: qmf::Analysis,
    synthesis: [qmf::Synthesis; 2],
    decorrelator: Decorrelator,
    mixer: Mixer,
}

impl<'a> Plan<'a> {
    pub(super) fn prepare(
        config: Spatial,
        rate: u32,
        extensions: &'a [ExtensionPayload],
        mode: SynthesisMode,
    ) -> Result<Self, SpatialError> {
        let mut data = extensions
            .iter()
            .filter_map(|ext| Some((ext.bits.start, ext.ld_spatial.as_deref()?)));
        let (bit, payload) = data.next().ok_or(SpatialError::MissingFrame)?;
        if let Some((bit, _)) = data.next() {
            return Err(SpatialError::MultipleFrames { bit });
        }
        let frame = payload
            .spatial_frame
            .as_ref()
            .ok_or(SpatialError::UnsupportedPayload { bit })?;
        let (smoothing, mut reconstruction) = match &frame.tail {
            Ok(tail) => (&tail.smoothing, SpatialReconstruction::Complete),
            // Permit one absent final mode after all vectors. Do not
            // extrapolate additional missing sets or shaping parameters.
            Err(missing)
                if mode != SynthesisMode::Verify
                    && missing.completed.len() + 1 == frame.bs_param_slot.len() =>
            {
                (
                    &missing.completed,
                    SpatialReconstruction::Unsmoothed {
                        set: missing.completed.len(),
                    },
                )
            }
            Err(missing) => return Err(SpatialError::IncompleteSmoothing { bit: missing.bit }),
        };
        let mut sets = Vec::with_capacity(frame.bs_param_slot.len());
        for (set, &slot) in frame.bs_param_slot.iter().enumerate() {
            let missing = SpatialError::MissingReference { bit, set };
            let cld = match frame.ott_cld.indices[set].values() {
                Some(levels) => levels,
                None if set == 0
                    && frame.bs_independency_flag
                    && frame.ott_cld.bs_data_mode[set] == DataMode::Keep
                    && frame.bs_param_slot.len() == 1
                    && frame.tail.is_err() =>
                {
                    reconstruction = SpatialReconstruction::InitialBalance;
                    &[0; 23][..config.resolution.bands()]
                }
                None => return Err(missing),
            };
            let icc = frame.ott_icc.indices[set].values().ok_or(missing)?;
            let smoothing = smoothing.get(set);
            sets.push(Parameters {
                end: usize::from(slot) + 1,
                cld,
                icc,
                smoothing,
            });
        }
        Ok(Self {
            config,
            width: Spatial::bands(rate),
            sets,
            extensions,
            reconstruction,
        })
    }

    pub(super) fn render(
        &self,
        previous: Option<&State>,
        source: Downmix<'_>,
    ) -> Result<(Box<State>, Vec<f32>), DecodeError> {
        let mut filters = previous
            .map(|s| s.filters.clone())
            .unwrap_or_else(|| Filters {
                analysis: qmf::Analysis::default(),
                synthesis: Default::default(),
                decorrelator: Decorrelator::new(self.width),
                mixer: Mixer::new(self.config.resolution.bands()),
            });
        let mut left = match source {
            Downmix::Core(input) => filters.analysis.downmix(input, self.width),
            Downmix::Replicated(input) => input,
        };
        if left.len() != usize::from(self.config.slots) {
            return Err(SpatialError::Downmix.into());
        }
        let mut right = vec![qmf::SILENCE; left.len()];
        let stereo = &self.config.stereo;
        let gain = match stereo.bs_fixed_gain_dmx {
            7 => 4.,
            index => (f64::from(index) / 4.).exp2(),
        };
        let mut start = 0;
        let mixer = &mut filters.mixer;
        for (i, params) in self.sets.iter().enumerate() {
            let period = params.end - start;
            mixer.prepare(params.cld, params.icc, params.smoothing, period);
            // A variable final position can precede the last slot. Hold
            // the last target matrix for the remaining time.
            let end = if i + 1 == self.sets.len() {
                left.len()
            } else {
                params.end
            };
            for t in start..end {
                let diffuse = filters
                    .decorrelator
                    .apply(&left[t], stereo.bs_decorr_config);
                let alpha = ((t + 1 - start) as f64 / period as f64).min(1.);
                for (b, range) in bands(self.config.resolution, self.width).enumerate() {
                    let m = mixer.previous[b].toward(mixer.target[b], alpha);
                    for k in range {
                        let dry = left[t][k];
                        let wet = diffuse[k] * m.diffuse;
                        left[t][k] = (dry * m.left + wet) * gain;
                        right[t][k] = (dry * m.right - wet) * gain;
                    }
                }
            }
            start = end;
        }
        let mut pcm = vec![0.; 2 * self.width * left.len()];
        for (i, rows) in [left, right].into_iter().enumerate() {
            let samples = filters.synthesis[i].join(&rows, self.width == 64, qmf::Bank::Spatial);
            for (out, value) in pcm[i..].iter_mut().step_by(2).zip(samples) {
                if !value.is_finite() {
                    return Err(DecodeError::NonFinite { channel: i as u8 });
                }
                *out = value;
            }
        }
        let history = spatial::History::last(self.extensions).ok_or(SpatialError::MissingFrame)?;
        Ok((Box::new(State { history, filters }), pcm))
    }
}
