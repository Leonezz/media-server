//! Cold replay by producing picture. No display-only grain or sibling
//! reconstruction is substituted for a DPB read.
use std::collections::BTreeMap;

use analyzer_core::{
    AnalysisSession, SubUnitId,
    presentation::{DisplayEventId, PictureId},
};
use analyzer_playback::{
    DecodedVideoFrame, FrameError, PlaneLayout,
    dependencies::{
        Link, MAX_PROBES, Point, ReadRole, SampleRead,
        native::{
            Av2AffinePrediction, Av2AffineSource, Av2CompoundWeight, Av2Cwp, Av2CwpSource,
            Av2DifferenceMask, Av2Filter, Av2ImplicitMask, Av2SamplePrediction, Av2ScaledGrid,
            Av2WarpKernel, Av2WedgeMask, Contribution, MAX_INPUT_READS, MaskSample, Operation,
            Positions, Request, Sample, Samples, Sources,
        },
    },
    model::{Av2Translation, BlockRect},
    reconstruction::Component,
};
use codec_av2::decode::block_map::{
    AffineSource, CompoundBlend, FilterMode, PreparedSample, SampleTap, WarpKernel,
};

use super::av2_blocks::Av2Plan;
use super::{
    Av2, Av2Render, DecodePurpose, FrameSyntax, PictureTarget, Selection, av2_blocks,
    av2_references, replay,
};

mod vvc;

/// A replay contains at most one dependency graph's worth of probes.
pub fn native_samples(
    session: &AnalysisSession,
    request: Request<'_>,
    remaining: &mut usize,
    stop: &mut dyn FnMut() -> bool,
) -> Samples {
    if matches!(request.positions, Positions::Coded(points) if !(1..=MAX_PROBES).contains(&points.len()))
    {
        return Err(Link::ProbeLimit);
    }
    let target = target(session, request.picture)?;
    let record = session.frame(target.record).ok_or(Link::MissingIndex)?;
    if record.codec == analyzer_inputs::codecs::AV2 {
        av2_samples(session, request, target, remaining, stop)
    } else if record.codec == analyzer_inputs::codecs::VVC {
        vvc::samples(session, request, target, stop)
    } else {
        Err(Link::Unverified)
    }
}

fn target(session: &AnalysisSession, picture: PictureId) -> Result<PictureTarget, Link> {
    let target = PictureTarget::reconstruction(session, picture).map_err(|_| Link::MissingIndex)?;
    let record = session.frame(target.record).ok_or(Link::MissingIndex)?;
    if record.is_corrupted || record.is_error_propagated {
        return Err(Link::Damaged);
    }
    Ok(target)
}

fn failed(error: FrameError) -> Link {
    if error.is_replay_limit() {
        Link::ReplayLimit
    } else {
        Link::DecodeFailed
    }
}

fn verify(frame: &DecodedVideoFrame) -> Result<(), Link> {
    if frame
        .picture_hash
        .as_ref()
        .is_some_and(|hash| !hash.is_verified())
    {
        return Err(Link::Unverified);
    }
    Ok(())
}

struct Picture {
    frame: DecodedVideoFrame,
    crop: BlockRect,
}

impl Picture {
    fn at(&self, component: Component, coded: Point) -> Option<u16> {
        let window = self.frame.layout().window(component, self.crop)?;
        self.frame.component_sample(
            component,
            (
                coded.0.checked_sub(window.x)?,
                coded.1.checked_sub(window.y)?,
            ),
        )
    }

    fn points<'a>(&self, request: Request<'a>) -> Result<std::borrow::Cow<'a, [Point]>, Link> {
        match request.positions {
            Positions::Coded(points) => Ok(points.into()),
            Positions::Lock {
                visible: (x, y), ..
            } => {
                if x >= self.crop.width || y >= self.crop.height {
                    return Err(Link::OutsideCrop);
                }
                let luma = (
                    self.crop.x.checked_add(x).ok_or(Link::OutsideCrop)?,
                    self.crop.y.checked_add(y).ok_or(Link::OutsideCrop)?,
                );
                let coded = self
                    .frame
                    .layout()
                    .point(request.component, luma)
                    .ok_or(Link::OutsideCrop)?;
                Ok(vec![coded].into())
            }
        }
    }
}

fn av2_picture(
    session: &AnalysisSession,
    target: PictureTarget,
    display: Option<DisplayEventId>,
    observe: bool,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(Picture, Option<av2_references::InactiveCopy>), Link> {
    let record = session.frame(target.record).ok_or(Link::MissingIndex)?;
    let render = if let Some(event) = display {
        let graph = session.presentation();
        let trigger = graph
            .display(event)
            .and_then(|e| graph.action(e.trigger))
            .ok_or(Link::MissingIndex)?;
        let selection =
            PictureTarget::display(session, trigger.record, DecodePurpose::Display(event))
                .map_err(|_| Link::MissingIndex)?;
        if selection.picture != target.picture {
            return Err(Link::InputMismatch);
        }
        Av2Render::resolve(session, selection).map_err(|_| Link::Unverified)?
    } else {
        Av2Render::Reconstruction
    };
    let mut metadata = None;
    let selection = Selection {
        record,
        target,
        purpose: DecodePurpose::Analysis,
    };
    let mut cold = None;
    let frame = replay(
        session,
        selection,
        |_| &mut cold,
        stop,
        &mut None,
        |decoder: &mut Av2, input, chosen, stop| {
            let decoded = decoder.advance(&input, observe && chosen.is_some(), stop)?;
            if chosen.is_none() {
                return Ok(None);
            }
            let decoded = decoded.ok_or("Missing AV2 reconstruction")?;
            let output = match render {
                Av2Render::Redisplay(assembly) => assembly,
                _ => input.assembly,
            };
            let grain = !matches!(render, Av2Render::Reconstruction)
                && matches!(
                    output.syntax,
                    FrameSyntax::Av2 {
                        film_grain: Some(_),
                        ..
                    }
                );
            metadata = Some((
                decoded.picture.visible_rect(),
                decoded
                    .prediction
                    .and_then(av2_references::Prediction::inactive),
                grain,
            ));
            Av2::render(input, Av2Render::Reconstruction, true, decoded, stop)
        },
    )
    .map_err(failed)?;
    verify(&frame)?;
    let ((x, y, width, height), copy, grain) = metadata.ok_or(Link::NoReconstruction)?;
    if grain {
        return Err(Link::Unverified);
    }
    Ok((
        Picture {
            frame,
            crop: BlockRect {
                x,
                y,
                width,
                height,
            },
        },
        copy,
    ))
}

enum Leg<T> {
    Single(Contribution, u16),
    Average(Contribution, T),
}

struct Probe<T> {
    unit: SubUnitId,
    value: u16,
    legs: [Option<Result<Leg<T>, Link>>; 2],
}

impl<T> Probe<T> {
    fn finish(
        self,
        coded: Point,
        bit_depth: u8,
        layout: PlaneLayout,
        combine: impl FnOnce(T, T, &mut [Contribution; 2]) -> Option<u16>,
    ) -> Result<Sample, Link> {
        let [l0, l1] = self.legs;
        let (sources, predicted) = match (l0.transpose()?, l1.transpose()?) {
            (Some(Leg::Single(input, value)), None) | (None, Some(Leg::Single(input, value))) => {
                (Sources::Single(input), value)
            }
            (Some(Leg::Average(a, x)), Some(Leg::Average(b, y))) => {
                let mut inputs = [a, b];
                let value = combine(x, y, &mut inputs).ok_or(Link::InputMismatch)?;
                (Sources::Average(inputs), value)
            }
            _ => return Err(Link::InputMismatch),
        };
        if predicted != self.value {
            return Err(Link::InputMismatch);
        }
        Ok(Sample {
            unit: self.unit,
            coded,
            value: self.value,
            bit_depth,
            layout,
            sources,
        })
    }
}
struct Av2Read {
    source: SubUnitId,
    ref_idx: u8,
    slot: u8,
    plan: Option<Av2Plan>,
}

impl Av2Read {
    fn predict(
        &self,
        source: &Picture,
        component: Component,
        coded: Point,
        reference: PictureId,
    ) -> Result<Leg<PreparedSample>, Link> {
        let input = |operation, reads| Contribution {
            reference,
            operation,
            reads,
        };
        let ref_idx = self.ref_idx;
        let slot = self.slot;
        let source_unit = self.source;
        let Some(input_plan) = self.plan else {
            let value = source.at(component, coded).ok_or(Link::OutsideCrop)?;
            return Ok(Leg::Single(
                input(
                    Operation::Av2InactiveCopy {
                        ref_idx,
                        slot,
                        source_unit,
                    },
                    vec![SampleRead::new(coded, value, ReadRole::IntegerSample)],
                ),
                value,
            ));
        };
        let (count, integer) = match input_plan {
            Av2Plan::Translation(_, plan) => (plan.tap_count(), plan.filter().is_none()),
            Av2Plan::Affine(plan) => (plan.tap_count(), false),
        };
        if !(1..=MAX_INPUT_READS).contains(&count) {
            return Err(Link::ProbeLimit);
        }
        let mut reads = Vec::with_capacity(count);
        let mut failure = Link::PredictionFailed;
        let read = |tap: SampleTap| {
            let Some(value) = source.at(component, tap.at) else {
                failure = Link::OutsideCrop;
                return None;
            };
            let role = match tap.weights {
                _ if integer => ReadRole::IntegerSample,
                [0, _] | [_, 0] => ReadRole::LoadedOnly,
                pair => ReadRole::Fir(pair),
            };
            let mut read = SampleRead::new(tap.at, value, role);
            read.extended_from = tap.extended_from;
            reads.push(read);
            Some(value)
        };
        let (mv, plan) = match input_plan {
            Av2Plan::Translation(mv, plan) => (mv, plan),
            Av2Plan::Affine(plan) => {
                let prediction = |interpolated| Av2AffinePrediction {
                    ref_idx,
                    slot,
                    source_unit,
                    source: match plan.source() {
                        AffineSource::Local => Av2AffineSource::Local,
                        AffineSource::Global => Av2AffineSource::Global,
                    },
                    matrix: plan.matrix(),
                    current_size: plan.current_size(),
                    reference_size: plan.reference_size(),
                    unit_origin: plan.unit_origin(),
                    kernel: match plan.kernel() {
                        WarpKernel::Affine8x8 { shear } => Av2WarpKernel::Affine8x8 { shear },
                        WarpKernel::Extended4x4 {
                            phase_64,
                            bounds,
                            step_1024,
                        } => Av2WarpKernel::Extended4x4 {
                            phase_64,
                            bounds,
                            step_1024,
                        },
                    },
                    reference_extent: plan.reference_extent(),
                    coefficient_denominator: Av2AffinePrediction::COEFFICIENT_DENOMINATOR,
                    interpolated,
                };
                if let Some(ref_list) = plan.ref_list() {
                    let prepared = plan.prepare(read).ok_or(failure)?;
                    let operation = Operation::Av2CompoundAffine {
                        wedge_mask: None,
                        ref_list,
                        fractional_bits: prepared.fractional_bits(),
                        prediction: prediction(prepared.interpolated()),
                    };
                    return Ok(Leg::Average(input(operation, reads), prepared));
                }
                let predicted = plan.predict(read).ok_or(failure)?;
                let operation = Operation::Av2AffinePrediction(prediction(i32::from(predicted)));
                return Ok(Leg::Single(input(operation, reads), predicted));
            }
        };
        let scale = plan.scaled_grid().map(|grid| Av2ScaledGrid {
            current_size: grid.current_size,
            reference_size: grid.reference_size,
            block_origin: grid.block_origin,
            block_size: grid.block_size,
            start_1024: grid.start_1024,
            step_1024: grid.step_1024,
        });
        if let Some(grid) = scale {
            let crop = source.crop;
            if crop
                .x
                .checked_add(crop.width)
                .is_none_or(|end| end > grid.reference_size[0])
                || crop
                    .y
                    .checked_add(crop.height)
                    .is_none_or(|end| end > grid.reference_size[1])
            {
                return Err(Link::InputMismatch);
            }
        }
        let axes = Av2Translation::component_denominators(source.frame.layout(), component)
            .ok_or(Link::Unverified)?;
        let component_denominators = (component != Component::Y).then_some(axes);
        let delta = [mv.dx_8, mv.dy_8];
        let denominator = Av2Translation::DENOMINATOR;
        let filter = match plan.filter() {
            Some(FilterMode::Regular8Tap) => Some(Av2Filter::Regular),
            Some(FilterMode::Smooth8Tap) => Some(Av2Filter::Smooth),
            Some(FilterMode::Sharp8Tap) => Some(Av2Filter::Sharp),
            Some(FilterMode::Bilinear) => Some(Av2Filter::Bilinear),
            Some(FilterMode::Switchable) => return Err(Link::Unverified),
            None => None,
        };
        let prediction = |interpolated| Av2SamplePrediction {
            ref_idx,
            slot,
            source_unit,
            delta,
            denominator,
            component_denominators,
            phase_16: plan.phase(),
            filter,
            coefficient_denominator: Av2SamplePrediction::COEFFICIENT_DENOMINATOR,
            reference_extent: plan.reference_extent(),
            interpolated,
        };
        if let Some(ref_list) = plan.ref_list() {
            let prepared = plan.prepare(read).ok_or(failure)?;
            let operation = Operation::Av2CompoundTranslation {
                ref_list,
                scale,
                // Only the joint operation can resolve a difference mask.
                weighting: None,
                fractional_bits: prepared.fractional_bits(),
                prediction: prediction(prepared.interpolated()),
            };
            return Ok(Leg::Average(input(operation, reads), prepared));
        }
        let predicted = plan.predict(read).ok_or(failure)?;
        let operation = if let Some(scale) = scale {
            Operation::Av2ScaledTranslation {
                scale,
                prediction: prediction(i32::from(predicted)),
            }
        } else if filter.is_some() {
            Operation::Av2FractionalTranslation(prediction(i32::from(predicted)))
        } else {
            Operation::Av2IntegerTranslation {
                ref_idx,
                slot,
                source_unit,
                delta,
                denominator,
                component_denominators,
            }
        };
        Ok(Leg::Single(input(operation, reads), predicted))
    }
}

fn combine_av2(
    a: PreparedSample,
    b: PreparedSample,
    inputs: &mut [Contribution; 2],
    luma: &[[PreparedSample; 2]],
) -> Option<u16> {
    let result = if luma.is_empty() {
        a.combine(b)?
    } else {
        a.combine_with_luma(b, luma)?
    };
    for (input, blend) in inputs.iter_mut().zip(result.inputs) {
        let weight = match blend {
            CompoundBlend::EqualAverage => None,
            CompoundBlend::ImplicitMask { weight } => {
                Some(Av2CompoundWeight::ImplicitMask(Av2ImplicitMask {
                    weight,
                    denominator: Av2ImplicitMask::DENOMINATOR,
                }))
            }
            CompoundBlend::DifferenceMask { weight, inverted } => {
                Some(Av2CompoundWeight::DifferenceMask(Av2DifferenceMask {
                    weight,
                    denominator: Av2DifferenceMask::DENOMINATOR,
                    inverted,
                }))
            }
            CompoundBlend::WedgeMask {
                weight,
                index,
                inverted,
            } => Some(Av2CompoundWeight::WedgeMask(Av2WedgeMask {
                index,
                inverted,
                weight,
                denominator: Av2WedgeMask::DENOMINATOR,
            })),
            CompoundBlend::Cwp { weight, inherited } => Some(Av2CompoundWeight::Cwp(Av2Cwp {
                weight,
                denominator: Av2Cwp::DENOMINATOR,
                source: if inherited {
                    Av2CwpSource::SkipCandidate
                } else {
                    Av2CwpSource::Explicit
                },
            })),
        };
        match (&mut input.operation, weight) {
            (Operation::Av2CompoundTranslation { weighting, .. }, w) => *weighting = w,
            (
                Operation::Av2CompoundAffine { wedge_mask, .. },
                Some(Av2CompoundWeight::WedgeMask(mask)),
            ) => *wedge_mask = Some(mask),
            (Operation::Av2CompoundAffine { .. }, None) => {}
            _ => return None,
        }
    }
    Some(result.value)
}

struct Av2Probe {
    target: Probe<PreparedSample>,
    luma: Vec<(Point, Probe<PreparedSample>)>,
}

impl Av2Probe {
    fn finish(self, coded: Point, bit_depth: u8, layout: PlaneLayout) -> Result<Sample, Link> {
        let mut pairs = Vec::with_capacity(self.luma.len());
        let mut luma = Vec::with_capacity(self.luma.len());
        for (at, probe) in self.luma {
            let sample = probe.finish(at, bit_depth, layout, |a, b, inputs| {
                pairs.push([a, b]);
                combine_av2(a, b, inputs, &[])
            })?;
            let Sources::Average(inputs) = sample.sources else {
                return Err(Link::InputMismatch);
            };
            luma.push(MaskSample {
                at,
                value: sample.value,
                inputs,
            });
        }
        let mut sample = self
            .target
            .finish(coded, bit_depth, layout, |a, b, inputs| {
                combine_av2(a, b, inputs, &pairs)
            })?;
        if !luma.is_empty() {
            let Sources::Average(inputs) = sample.sources else {
                return Err(Link::InputMismatch);
            };
            sample.sources = Sources::MaskedChroma { inputs, luma };
        }
        Ok(sample)
    }
}

fn av2_reads(
    copy: Option<(SubUnitId, av2_references::InactiveCopy)>,
    map: Option<&av2_blocks::Observation>,
    component: Component,
    coded: Point,
) -> Option<(SubUnitId, [Option<Av2Read>; 2])> {
    if let Some((unit, copy)) = copy {
        let read = Av2Read {
            source: copy.source,
            ref_idx: copy.ref_idx,
            slot: copy.slot,
            plan: None,
        };
        return Some((unit, [Some(read), None]));
    }
    let (block, first, second) = map?.sample_at(component, coded)?;
    if block.references[1].is_some() != second.is_some() {
        return None;
    }
    let mut reads = [None, None];
    for (i, plan) in [Some(first), second].into_iter().enumerate() {
        if let Some(plan) = plan {
            let r = block.references[i]?;
            reads[i] = Some(Av2Read {
                source: r.source,
                ref_idx: r.ref_idx,
                slot: r.slot,
                plan: Some(plan),
            });
        }
    }
    Some((block.unit_id, reads))
}

fn av2_samples(
    session: &AnalysisSession,
    request: Request<'_>,
    owner: PictureTarget,
    remaining: &mut usize,
    stop: &mut dyn FnMut() -> bool,
) -> Samples {
    let display = match request.positions {
        Positions::Lock { display, .. } => display,
        Positions::Coded(_) => None,
    };
    let component = request.component;
    let (current, copy) = av2_picture(session, owner, display, true, stop)?;
    let action = session
        .presentation()
        .action(owner.producer)
        .ok_or(Link::MissingIndex)?;
    let unit = *action.units.first().ok_or(Link::MissingIndex)?;
    let map = current
        .frame
        .blocks
        .as_ref()
        .and_then(|b| b.native::<av2_blocks::Observation>());
    let layout = current.frame.layout();
    if layout.sampling(component).is_none() || (copy.is_none() && map.is_none()) {
        return Err(Link::Unverified);
    }
    let copy = copy.map(|copy| (unit, copy));
    let bit_depth = current.frame.source_bit_depth();
    let points = current.points(request)?;
    // Prepare a whole mask footprint before adding any reference requests
    // to the shared replay groups. Each sample still has exactly two slots
    // at most, even if both are supplied by the same reconstruction.
    struct Planned {
        unit: SubUnitId,
        value: u16,
        reads: [Option<(PictureId, Av2Read)>; 2],
    }
    let plan = |component, coded| -> Result<Planned, Link> {
        let value = current.at(component, coded).ok_or(Link::OutsideCrop)?;
        let (unit, inputs) = av2_reads(copy, map, component, coded).ok_or(Link::Unverified)?;
        let mut reads = [None, None];
        for (dst, input) in reads.iter_mut().zip(inputs) {
            if let Some(read) = input {
                let reference =
                    av2_references::resolve(session, action, owner.picture, read.source)
                        .map_err(|_| Link::MissingReference)?;
                *dst = Some((reference, read));
            }
        }
        Ok(Planned { unit, value, reads })
    };
    let mut capacity = MAX_PROBES - points.len();
    let mut groups = BTreeMap::new();
    let mut probes = points
        .iter()
        .enumerate()
        .map(|(index, &coded)| {
            let target = plan(component, coded)?;
            let mut mask = Vec::new();
            if let Some((_, read)) = &target.reads[0]
                && let Some(Av2Plan::Translation(_, input)) = read.plan
            {
                let positions = input.mask_luma_points();
                if positions.len() > capacity.min(*remaining) {
                    return Err(Link::ProbeLimit);
                }
                mask.reserve_exact(positions.len());
                for at in positions {
                    let point = plan(Component::Y, at)?;
                    if point.unit != target.unit {
                        return Err(Link::InputMismatch);
                    }
                    mask.push((at, point));
                }
            }
            // Charge once, before the first source replay. A later failed
            // read consumed work but must not publish partial evidence.
            *remaining -= mask.len();
            capacity -= mask.len();
            let mut enqueue = |Planned { unit, value, reads }, aux| {
                let mut legs = [None, None];
                for (leg, read) in reads.into_iter().enumerate() {
                    if let Some((reference, read)) = read {
                        groups
                            .entry(reference)
                            .or_insert_with(Vec::new)
                            .push((index, aux, leg, read));
                        legs[leg] = Some(Err(Link::Unverified));
                    }
                }
                Probe { unit, value, legs }
            };
            Ok(Av2Probe {
                target: enqueue(target, None),
                luma: mask
                    .into_iter()
                    .enumerate()
                    .map(|(i, (at, point))| (at, enqueue(point, Some(i))))
                    .collect(),
            })
        })
        .collect::<Vec<_>>();
    // Only a whole-picture copy requires identical visible windows. Release
    // the current pixels and block map before reconstructing any source.
    let copy_crop = copy.map(|_| current.crop);
    drop(current);
    for (reference, group) in groups {
        if stop() {
            return Err(Link::DecodeFailed);
        }
        let source = target(session, reference).and_then(|target| {
            let (source, _) = av2_picture(session, target, None, false, stop)?;
            if source.frame.source_bit_depth() != bit_depth
                || source.frame.layout() != layout
                || copy_crop.is_some_and(|crop| source.crop != crop)
            {
                return Err(Link::InputMismatch);
            }
            Ok(source)
        });
        for (index, aux, leg, read) in group {
            let probe = probes[index].as_mut().map_err(|reason| *reason)?;
            let (component, coded, probe) = match aux {
                Some(i) => {
                    let (at, point) = &mut probe.luma[i];
                    (Component::Y, *at, point)
                }
                None => (component, points[index], &mut probe.target),
            };
            probe.legs[leg] = Some(
                source
                    .as_ref()
                    .map_err(|e| *e)
                    .and_then(|source| read.predict(source, component, coded, reference)),
            );
        }
    }
    Ok(probes
        .into_iter()
        .zip(points.iter().copied())
        .map(|(probe, coded)| probe?.finish(coded, bit_depth, layout))
        .collect())
}
