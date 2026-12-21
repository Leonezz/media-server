//! Map reads verified by the codec to the indexed source pictures.
use analyzer_playback::{
    dependencies::{Point, ReadRole, SampleRead},
    reconstruction::Component,
    regions::{EvidenceError, PredictorInputs},
};
use codec_vp9::decode::Tap;

use super::{Map, motion};

impl Map {
    pub(super) fn inputs(
        &self,
        point: Point,
        component: Component,
    ) -> Result<Vec<PredictorInputs>, EvidenceError> {
        let (x, y) = analyzer_playback::regions::RegionProbe::plane_layout(self)
            .point(component, point)
            .ok_or(EvidenceError::OutsidePicture)?;
        let predictions = self
            .inspection
            .prediction(component as usize, x as usize, y as usize)
            .ok_or(EvidenceError::Unverified)?;
        let mut inputs = Vec::with_capacity(predictions.len());
        for prediction in predictions {
            let mut input = PredictorInputs {
                component,
                note: None,
                picture: None,
                prediction: None,
                motion: None,
                reads: Vec::new(),
                defaults: Vec::new(),
                source_patch: None,
            };
            if let Some(source) = prediction.source {
                input.picture = Some(
                    self.before[usize::from(source.slot)].ok_or(EvidenceError::MissingReference)?,
                );
                input.prediction = Some(prediction.value);
                input.motion = Some(motion(source.motion, 16));
                input.source_patch = Some(source.patch);
            }
            for read in prediction.reads {
                let role = match read.tap {
                    Tap::Top => ReadRole::Top,
                    Tap::Left => ReadRole::Left,
                    Tap::Corner => ReadRole::Corner,
                    Tap::Center => ReadRole::Center,
                    Tap::Fir(weights) => ReadRole::Fir(weights),
                };
                if let Some(at) = read.at {
                    let mut sample = SampleRead::new(at, read.value, role);
                    sample.extended_from = read.extended_from;
                    input.reads.push(sample);
                } else {
                    input.defaults.push((role, read.value));
                }
            }
            inputs.push(input);
        }
        Ok(inputs)
    }
}
