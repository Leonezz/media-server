//! Convert a verified sample and its original predictor reads to presentation values.
use analyzer_playback::{
    dependencies::{Point, ReadRole, SampleRead},
    model::BlockRect,
    reconstruction::{
        Component, DcGroup, ReconstructionBlock, ResidualSource, Scan, Transform, TransformKind,
    },
    regions::{EvidenceError, PredictorInputs, SampleEvidence, SampleStage},
};
use codec_vp8::decode::{Component as Plane, ProbeError, SCAN, Tap};

use super::Observation;

fn unsigned(values: [u8; 16]) -> Vec<u16> {
    values.into_iter().map(u16::from).collect()
}
fn signed(values: [i16; 16]) -> Vec<i32> {
    values.into_iter().map(i32::from).collect()
}
fn scan(start: usize) -> Vec<u16> {
    SCAN[start..].iter().map(|&i| i as u16).collect()
}

impl Observation {
    pub(super) fn trace(
        &self,
        (x, y): Point,
        component: Component,
    ) -> Result<SampleEvidence, EvidenceError> {
        let plane = match component {
            Component::Y => Plane::Y,
            Component::Cb => Plane::U,
            Component::Cr => Plane::V,
        };
        let (_, block) = self
            .inspection
            .block_at(x, y)
            .ok_or(EvidenceError::OutsidePicture)?;
        let sample = self.inspection.sample(x, y, plane).map_err(|e| match e {
            ProbeError::Outside => EvidenceError::OutsidePicture,
            ProbeError::NoSamples => EvidenceError::NotCaptured,
            ProbeError::Budget => EvidenceError::Budget,
            ProbeError::MissingReference => EvidenceError::MissingReference,
            ProbeError::Mismatch => EvidenceError::Unverified,
        })?;
        let dc = sample.second_order.map(|group| DcGroup {
            columns: 4,
            scan_to_raster: scan(0),
            levels: signed(group.levels),
            hadamard: signed(group.dc),
            dequantized: signed(group.scaled),
            selected: sample.transform,
        });
        let source = if block.skip == Some(true) {
            ResidualSource::Skip
        } else if sample.levels == [0; 16] && sample.scaled[0] == 0 {
            ResidualSource::Uncoded
        } else {
            ResidualSource::Coded(Box::new(Transform {
                kind: TransformKind::Dct,
                qp: Some(i32::from(block.quantizer.index)),
                scan: Scan::Zigzag,
                scan_to_raster: scan(usize::from(dc.is_some())),
                levels: signed(sample.levels),
                dequantized: Some(signed(sample.scaled)),
                before_modification: None,
            }))
        };

        let mut inputs = PredictorInputs {
            component,
            note: None,
            prediction: None,
            picture: match block.reference() {
                Some(slot) => Some(
                    self.references.prior[slot as usize].ok_or(EvidenceError::MissingReference)?,
                ),
                None => None,
            },
            motion: self.motion((x, y), plane),
            reads: Vec::with_capacity(sample.reads.len()),
            defaults: Vec::new(),
            source_patch: sample.integer.map(unsigned),
        };
        for read in sample.reads {
            let role = match read.kind {
                Tap::Top => ReadRole::Top,
                Tap::Left => ReadRole::Left,
                Tap::Corner => ReadRole::Corner,
                Tap::Center => ReadRole::Center,
                Tap::Filter(weights) => ReadRole::Fir(weights),
            };
            let value = u16::from(read.value);
            if let Some(at) = read.position {
                let mut mapped = SampleRead::new(at, value, role);
                mapped.extended_from = read.extended_from;
                inputs.reads.push(mapped);
            } else {
                inputs.defaults.push((role, value));
            }
        }
        let stages = sample
            .filtered
            .into_iter()
            .map(|values| SampleStage {
                name: if self.inspection.simple {
                    "Simple loop filter"
                } else {
                    "Normal loop filter"
                },
                values: unsigned(values),
            })
            .collect();
        Ok(SampleEvidence {
            rows: analyzer_playback::regions::SampleRows::Frame,
            fields: Vec::new(),
            resampling: None,
            input_error: None,
            selected: sample.selected,
            block: ReconstructionBlock {
                rect: BlockRect {
                    x: sample.origin.0,
                    y: sample.origin.1,
                    width: 4,
                    height: 4,
                },
                source,
                dc,
                predictor: unsigned(sample.prediction),
                residual: signed(sample.residual),
                pre_filter: unsigned(sample.before),
            },
            inputs: vec![inputs],
            stages,
        })
    }
}
