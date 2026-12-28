//! Reconstruct the selected producer once per batch, then each supplying
//! picture once. A source outside its exported crop is not observable.
use std::collections::BTreeMap;

use analyzer_core::{AnalysisSession, FrameId, SubUnitId, presentation::PictureId};
use analyzer_playback::{
    DecodeState, PlaneLayout,
    dependencies::{
        Link, Point, ReadRole, SampleRead,
        native::{Operation, Request, Sample, Samples, VvcPrediction, VvcWeight},
    },
    model::PictureGeometry,
    reconstruction::Component,
};
use codec_vvc::decode::{UniMode, UniPlane, UniPrediction};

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
    let mut result = vec![Err(Link::Unverified); points.len()];
    let mut groups = BTreeMap::new();
    for (index, &at) in points.iter().enumerate() {
        if current.at(component, at).is_none() {
            result[index] = Err(Link::OutsideCrop);
        } else if let Some((prediction, unit, record)) = map.uni_at(plane, at) {
            groups
                .entry(record)
                .or_insert_with(Vec::new)
                .push((index, prediction, unit));
        }
    }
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
        for (index, prediction, unit) in group {
            result[index] = match &source {
                Ok((id, source)) => sample(
                    &current,
                    component,
                    points[index],
                    prediction,
                    unit,
                    *id,
                    source,
                ),
                Err(reason) => Err(*reason),
            };
        }
    }
    Ok(result)
}

fn sample(
    current: &Picture,
    component: Component,
    coded: Point,
    prediction: UniPrediction,
    unit: SubUnitId,
    reference: PictureId,
    source: &Picture,
) -> Result<Sample, Link> {
    let value = current.at(component, coded).ok_or(Link::OutsideCrop)?;
    if prediction.bit_depth != current.frame.source_bit_depth() {
        return Err(Link::InputMismatch);
    }
    let mut reads = Vec::new();
    let weight = prediction.weight().map(|w| VvcWeight {
        signalled: w.signalled,
        log2_denom: w.log2_denom,
        weight: w.weight,
        offset: w.offset,
    });
    let mut failure = Link::InputMismatch;
    let result = prediction
        .predict(|tap| {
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
        })
        .ok_or(failure)?;
    if result.value != value {
        return Err(Link::InputMismatch);
    }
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
        interpolated: result.interpolated,
        fractional_bits: result.fractional_bits,
        weight,
    };
    let operation = match prediction.mode {
        UniMode::Skip => Operation::VvcSkip(inputs),
        UniMode::Amvp => Operation::VvcAmvpNoResidual(inputs),
    };
    Ok(Sample {
        unit,
        coded,
        value,
        bit_depth: prediction.bit_depth,
        layout: current.frame.layout(),
        reference,
        operation,
        reads,
    })
}
