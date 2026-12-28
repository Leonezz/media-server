//! Reconstruct the selected producer once per batch, then each supplying
//! picture once. A source outside its exported crop is not observable.
use std::collections::BTreeMap;

use analyzer_core::{AnalysisSession, FrameId, SubUnitId, presentation::PictureId};
use analyzer_playback::{
    DecodeState, PlaneLayout,
    dependencies::{
        Link, Point, ReadRole, SampleRead,
        native::{
            Contribution, Operation, Request, Sample, Samples, Sources, VvcPrediction, VvcWeight,
        },
    },
    model::PictureGeometry,
    reconstruction::Component,
};
use codec_vvc::decode::{FilteredSample, UniMode, UniPlane, UniPrediction};

use super::{Picture, PictureTarget, Selection, failed, target, verify};
use crate::elementary::vvc_blocks::Observation;

fn load(
    session: &AnalysisSession,
    record: FrameId,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(PictureId, Picture, PictureGeometry), Link> {
    // The analysis selector addresses a single reconstruction even if this
    // record released a different picture or the producer itself was hidden.
    let frame = session.frame(record).ok_or(Link::MissingIndex)?;
    let owner = Selection::vvc_analysis(session, frame)
        .map_err(failed)?
        .target;
    if target(session, owner.picture)?.record != record {
        return Err(Link::InputMismatch);
    }
    let frame = match crate::playback()
        .video()
        .decode_for_scan(session, record, stop)
        .0
    {
        DecodeState::Ready(frame) => frame,
        DecodeState::CorruptedBestEffort { .. } => return Err(Link::Damaged),
        DecodeState::Undecodable { missing_prereq, .. } => return Err(failed(missing_prereq)),
    };
    verify(&frame)?;
    let geometry = frame
        .blocks
        .as_ref()
        .ok_or(Link::Unverified)?
        .picture_geometry();
    Ok((
        owner.picture,
        Picture {
            frame,
            crop: geometry.crop,
        },
        geometry,
    ))
}

pub(super) fn samples(
    session: &AnalysisSession,
    request: Request<'_>,
    owner: PictureTarget,
    stop: &mut dyn FnMut() -> bool,
) -> Samples {
    let (picture, current, geometry) = load(session, owner.record, stop)?;
    if picture != request.picture {
        return Err(Link::InputMismatch);
    }
    let component = request.component;
    let plane = match (component, current.frame.layout()) {
        (Component::Y, _) => UniPlane::Luma,
        (Component::Cb, PlaneLayout::Yuv420 | PlaneLayout::Yuv422 | PlaneLayout::Yuv444) => {
            UniPlane::Cb
        }
        (Component::Cr, PlaneLayout::Yuv420 | PlaneLayout::Yuv422 | PlaneLayout::Yuv444) => {
            UniPlane::Cr
        }
        _ => return Err(Link::Unverified),
    };
    let map = current
        .frame
        .blocks
        .as_ref()
        .and_then(|b| b.native::<Observation>())
        .ok_or(Link::Unverified)?;
    let points = current.points(request)?;
    // Each request contributes at most two lists, with at most one 8x8
    // kernel per list. Keep the reads, never the source frame, between batches.
    let mut groups = BTreeMap::new();
    let mut probes = points
        .iter()
        .enumerate()
        .map(|(index, &at)| {
            let value = current.at(component, at).ok_or(Link::OutsideCrop)?;
            let plan = map.prediction_at(plane, at).ok_or(Link::Unverified)?;
            let legs = plan.inputs.map(|input| {
                input.map(|(prediction, record)| {
                    groups
                        .entry(record)
                        .or_insert_with(Vec::new)
                        .push((index, prediction));
                    Err(Link::Unverified)
                })
            });
            Ok(Probe {
                unit: plan.unit,
                value,
                legs,
            })
        })
        .collect::<Vec<_>>();
    for (record, group) in groups {
        if stop() {
            return Err(Link::DecodeFailed);
        }
        let source = load(session, record, stop).and_then(|(id, frame, g)| {
            if id >= picture
                || g.coded_width != geometry.coded_width
                || g.coded_height != geometry.coded_height
                || frame.frame.layout() != current.frame.layout()
                || frame.frame.source_bit_depth() != current.frame.source_bit_depth()
            {
                return Err(Link::InputMismatch);
            }
            Ok((id, frame))
        });
        for (index, prediction) in group {
            let probe = probes[index].as_mut().map_err(|reason| *reason)?;
            probe.legs[prediction.list] = Some(match &source {
                Ok((id, source)) if prediction.bit_depth == current.frame.source_bit_depth() => {
                    read_leg(component, prediction, *id, source)
                }
                Ok(_) => Err(Link::InputMismatch),
                Err(reason) => Err(*reason),
            });
        }
    }
    Ok(probes
        .into_iter()
        .zip(points.iter().copied())
        .map(|(probe, coded)| probe?.finish(&current, coded))
        .collect())
}

enum Leg {
    Single(Contribution, u16),
    Average(Contribution, FilteredSample),
}

struct Probe {
    unit: SubUnitId,
    value: u16,
    legs: [Option<Result<Leg, Link>>; 2],
}

impl Probe {
    fn finish(self, current: &Picture, coded: Point) -> Result<Sample, Link> {
        let [l0, l1] = self.legs;
        let (sources, predicted) = match (l0.transpose()?, l1.transpose()?) {
            (Some(Leg::Single(input, value)), None) | (None, Some(Leg::Single(input, value))) => {
                (Sources::Single(input), value)
            }
            (Some(Leg::Average(a, x)), Some(Leg::Average(b, y))) => (
                Sources::Average([a, b]),
                x.average(y).ok_or(Link::InputMismatch)?,
            ),
            _ => return Err(Link::InputMismatch),
        };
        if predicted != self.value {
            return Err(Link::InputMismatch);
        }
        Ok(Sample {
            unit: self.unit,
            coded,
            value: self.value,
            bit_depth: current.frame.source_bit_depth(),
            layout: current.frame.layout(),
            sources,
        })
    }
}

fn read_leg(
    component: Component,
    prediction: UniPrediction,
    reference: PictureId,
    source: &Picture,
) -> Result<Leg, Link> {
    let mut reads = Vec::new();
    let weight = prediction.weight().map(|w| VvcWeight {
        signalled: w.signalled,
        log2_denom: w.log2_denom,
        weight: w.weight,
        offset: w.offset,
    });
    let mut failure = Link::InputMismatch;
    let read = |tap: codec_vvc::decode::UniTap| {
        let Some(value) = source.at(component, tap.at) else {
            failure = Link::OutsideCrop;
            return None;
        };
        let role = match tap.weights {
            _ if weight.is_some_and(|w| w.weight == 0) => ReadRole::LoadedOnly,
            [64, 64] => ReadRole::IntegerSample,
            [0, _] | [_, 0] => ReadRole::LoadedOnly,
            weights => ReadRole::Fir(weights),
        };
        let mut read = SampleRead::new(tap.at, value, role);
        if (tap.at.0 as i32, tap.at.1 as i32) != tap.requested {
            read.extended_from = Some(tap.requested);
        }
        reads.push(read);
        Some(value)
    };
    let (result, value) = if prediction.is_bidirectional() {
        (prediction.interpolate(read).ok_or(failure)?, None)
    } else {
        let prediction = prediction.predict(read).ok_or(failure)?;
        (prediction.filter, Some(prediction.value))
    };
    let inputs = VvcPrediction {
        slice: prediction.slice_index,
        list: prediction.list,
        slot: prediction.motion.ref_idx,
        poc: prediction
            .motion
            .reference
            .poc()
            .ok_or(Link::MissingReference)?,
        delta: result.delta,
        denominator: result.denominator,
        hpel_if_idx: prediction.hpel_if_idx,
        phase: result.phase,
        interpolated: result.interpolated(),
        fractional_bits: result.fractional_bits,
        weight,
    };
    let operation = match prediction.mode {
        UniMode::Skip => Operation::VvcSkip(inputs),
        UniMode::Amvp => Operation::VvcAmvpNoResidual(inputs),
    };
    let input = Contribution {
        reference,
        operation,
        reads,
    };
    Ok(match value {
        Some(value) => Leg::Single(input, value),
        None => Leg::Average(input, result),
    })
}
