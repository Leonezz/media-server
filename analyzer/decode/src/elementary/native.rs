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
        native::{Contribution, Operation, Positions, Request, Sample, Samples, Sources},
    },
    model::{Av2Translation, BlockRect},
    reconstruction::Component,
};

use super::{
    Av2, Av2Render, DecodePurpose, FrameSyntax, PictureTarget, Selection, av2_blocks,
    av2_references, replay,
};

mod vvc;

/// A replay contains at most one dependency graph's worth of probes.
pub fn native_samples(
    session: &AnalysisSession,
    request: Request<'_>,
    stop: &mut dyn FnMut() -> bool,
) -> Samples {
    if matches!(request.positions, Positions::Coded(points) if !(1..=MAX_PROBES).contains(&points.len()))
    {
        return Err(Link::ProbeLimit);
    }
    let target = target(session, request.picture)?;
    let record = session.frame(target.record).ok_or(Link::MissingIndex)?;
    if record.codec == analyzer_inputs::codecs::AV2 {
        av2_samples(session, request, target, stop)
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
    let frame = replay(
        session,
        selection,
        &mut None,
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
            metadata = Some((decoded.picture.visible_rect(), decoded.copy, grain));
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

struct Av2Read {
    unit: SubUnitId,
    source: SubUnitId,
    operation: Operation,
    at: Point,
    extended_from: Option<(i32, i32)>,
}

fn av2_read(
    copy: Option<(SubUnitId, av2_references::InactiveCopy)>,
    map: Option<&av2_blocks::Observation>,
    layout: PlaneLayout,
    component: Component,
    coded: Point,
) -> Option<Av2Read> {
    if let Some((unit, copy)) = copy {
        return Some(Av2Read {
            unit,
            source: copy.source,
            operation: Operation::Av2InactiveCopy {
                ref_idx: copy.ref_idx,
                slot: copy.slot,
                source_unit: copy.source,
            },
            at: coded,
            extended_from: None,
        });
    }
    let (block, read) = map?.integer_sample_at(component, coded)?;
    let axes = Av2Translation::component_denominators(layout, component)?;
    let r = block.references[0]?;
    let mv = r.translation?;
    Some(Av2Read {
        unit: block.unit_id,
        source: r.source,
        operation: Operation::Av2IntegerTranslation {
            ref_idx: r.ref_idx,
            slot: r.slot,
            source_unit: r.source,
            delta: [mv.dx_8, mv.dy_8],
            denominator: Av2Translation::DENOMINATOR,
            component_denominators: (component != Component::Y).then_some(axes),
        },
        at: read.at,
        extended_from: read.extended_from,
    })
}

fn av2_samples(
    session: &AnalysisSession,
    request: Request<'_>,
    owner: PictureTarget,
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
    // Different leaves can select different pictures in the same record.
    // Keep one plan per probe and replay each producer once, without maps.
    let mut groups = BTreeMap::new();
    let mut results = vec![Err(Link::Unverified); points.len()];
    for (index, &coded) in points.iter().enumerate() {
        let Some(value) = current.at(component, coded) else {
            results[index] = Err(Link::OutsideCrop);
            continue;
        };
        let Some(read) = av2_read(copy, map, layout, component, coded) else {
            continue;
        };
        let Ok(reference) = av2_references::resolve(session, action, owner.picture, read.source)
        else {
            results[index] = Err(Link::MissingReference);
            continue;
        };
        groups
            .entry(reference)
            .or_insert_with(Vec::new)
            .push((index, value, read));
    }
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
        for (index, value, read) in group {
            results[index] = source.as_ref().map_err(|e| *e).and_then(|source| {
                let input = source.at(component, read.at).ok_or(Link::OutsideCrop)?;
                if input != value {
                    return Err(Link::InputMismatch);
                }
                let mut sample = SampleRead::new(read.at, input, ReadRole::IntegerSample);
                sample.extended_from = read.extended_from;
                Ok(Sample {
                    unit: read.unit,
                    coded: points[index],
                    value,
                    bit_depth,
                    layout,
                    sources: Sources::Single(Contribution {
                        reference,
                        operation: read.operation,
                        reads: vec![sample],
                    }),
                })
            });
        }
    }
    Ok(results)
}
