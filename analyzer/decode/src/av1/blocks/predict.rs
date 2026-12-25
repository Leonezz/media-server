//! Presentation of prediction evidence verified by codec-av1.
use analyzer_playback::{
    dependencies::{Point, ReadRole, SampleRead},
    reconstruction::Component,
    regions::{EvidenceError, PredictorInputs},
};
use codec_av1::decode::{Contributor, PredictionDetail, PredictionError, Read, Tap};

use super::{Map, motion};

pub(super) fn error(error: PredictionError) -> EvidenceError {
    match error {
        PredictionError::Unavailable => EvidenceError::Budget,
        PredictionError::OutsidePicture => EvidenceError::OutsidePicture,
        PredictionError::MissingReference => EvidenceError::MissingReference,
        PredictionError::Mismatch => EvidenceError::Unverified,
    }
}

fn role(tap: Tap) -> ReadRole {
    match tap {
        Tap::Top => ReadRole::Top,
        Tap::Left => ReadRole::Left,
        Tap::Corner => ReadRole::Corner,
        Tap::Center => ReadRole::Center,
        Tap::Kernel => ReadRole::Kernel,
        Tap::Fir(weights) => ReadRole::Fir(weights),
    }
}

pub(super) fn sample(read: Read) -> Option<SampleRead> {
    Some(SampleRead {
        at: read.at?,
        value: read.value,
        role: role(read.tap),
        extended_from: read.extended_from,
    })
}

fn note(input: &Contributor) -> Option<String> {
    use PredictionDetail::*;
    Some(match input.detail {
        Plain if input.source.as_ref().is_some_and(|s| s.warped) => "Warped motion".to_owned(),
        Plain => return None,
        Palette { index, value } => format!("Palette[{index}] = {value}"),
        FilterIntra(taps) => format!("Filter Intra · 4×2 · {taps:?}"),
        Directional { angle, top, phase } => {
            let edge = if top { "↑" } else { "←" };
            format!("{angle}° · {edge} · ({}, {phase}) / 32", 32 - phase)
        }
        ChromaDc(dc) => format!("DC = {dc}"),
        Luma {
            alpha,
            selected,
            mean,
            delta,
        } => format!("CfL · Y · α={alpha} · Q3={selected} · μ={mean} · Δ={delta}"),
        Compound {
            raw,
            weight,
            denominator,
            shift,
        } => format!("{raw} × {weight}/{denominator} · Q{shift}"),
        InterIntra { weight } => {
            let mode = if input.source.is_some() {
                "Inter"
            } else {
                "Intra"
            };
            format!("{mode} × {weight}/64")
        }
        Overlap {
            prior,
            weight,
            value,
        } => format!(
            "OBMC · {prior} × {weight}/64 + {value} × {}/64",
            64 - weight
        ),
    })
}

impl Map {
    pub(super) fn inputs(
        &self,
        plane: usize,
        (x, y): Point,
    ) -> Result<Vec<PredictorInputs>, EvidenceError> {
        let predictions = self
            .inspection
            .prediction(plane, x as usize, y as usize)
            .map_err(error)?;
        let mut inputs = Vec::with_capacity(predictions.len());
        for prediction in predictions {
            let mut input = PredictorInputs {
                component: Component::ALL[prediction.plane],
                note: note(&prediction),
                picture: None,
                prediction: prediction.prediction,
                motion: None,
                reads: Vec::with_capacity(prediction.reads.len()),
                defaults: Vec::new(),
                source_patch: None,
            };
            if let Some(source) = prediction.source {
                input.picture = Some(match source.slot {
                    Some(slot) => {
                        self.before[usize::from(slot)].ok_or(EvidenceError::MissingReference)?
                    }
                    None => self.source.selected.picture,
                });
                let sampling = self
                    .layout
                    .sampling(input.component)
                    .ok_or(EvidenceError::Unverified)?;
                input.motion = Some(motion(source.motion, sampling));
                input.source_patch = Some(source.patch);
            }
            for read in prediction.reads {
                if let Some(mut sample) = sample(read) {
                    if matches!(prediction.detail, PredictionDetail::FilterIntra(_))
                        && matches!(read.tap, Tap::Kernel)
                    {
                        sample.role = ReadRole::PriorPrediction;
                    }
                    input.reads.push(sample);
                } else {
                    input.defaults.push((role(read.tap), read.value));
                }
            }
            inputs.push(input);
        }
        Ok(inputs)
    }
}
