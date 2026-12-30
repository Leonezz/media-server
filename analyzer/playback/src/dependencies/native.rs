//! A verified copy or translation. Two selected lists can supply the same
//! picture. Keep the separate operations even if their sample reads alias.
use analyzer_core::{
    AnalysisSession, FrameId, SubUnitId,
    presentation::{ActionKind, DecodeActionId, DisplayEventId, PictureId},
};
use serde::Serialize;

mod av2;
pub use av2::{
    Av2AffinePrediction, Av2AffineSource, Av2CompoundWeight, Av2Cwp, Av2CwpSource,
    Av2DifferenceMask, Av2Filter, Av2ImplicitMask, Av2SamplePrediction, Av2ScaledGrid,
    Av2WarpKernel, Av2WedgeMask,
};

/// Maximum logical samples in one separable prediction kernel.
pub const MAX_INPUT_READS: usize = 64;

use super::{
    DependencyError, DependencyGraph, DependencyResult, Edge, Limits, Link, Point, ReadRole, Root,
    SampleRead,
    regions::{Boundary, RegionAddress},
    source_name,
};
use crate::{
    DecodedVideoFrame, PlaneLayout,
    model::{Av2Translation, BlockRect},
    reconstruction::Component,
};

/// Only the lock is in visible luma coordinates. Recursive requests are
/// always pre-grain DPB positions on the coded grid of the chosen plane.
#[derive(Clone, Copy, Debug)]
pub enum Positions<'a> {
    Lock {
        visible: Point,
        display: Option<DisplayEventId>,
    },
    Coded(&'a [Point]),
}

#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub picture: PictureId,
    pub component: Component,
    pub positions: Positions<'a>,
}

/// Requested positions are prepaid. A replay also debits the remaining
/// probes for any auxiliary luma samples needed by a chroma prediction.
pub type Replay =
    fn(&AnalysisSession, Request<'_>, &mut usize, &mut dyn FnMut() -> bool) -> Samples;
pub type Samples = Result<Vec<Result<Sample, Link>>, Link>;

#[derive(Clone, Debug)]
pub struct Sample {
    pub unit: SubUnitId,
    pub coded: Point,
    pub bit_depth: u8,
    pub layout: PlaneLayout,
    pub value: u16,
    pub sources: Sources,
}

#[derive(Clone, Debug)]
pub enum Sources {
    Single(Contribution),
    /// Two inputs for H.266 bi-prediction or AV2 compound prediction.
    Average([Contribution; 2]),
    /// AV2 §7.13.3.30. Color predictions use the mask of the corresponding
    /// luma samples. These are computations in this picture, not DPB edges.
    MaskedChroma {
        inputs: [Contribution; 2],
        luma: Vec<MaskSample>,
    },
}

#[derive(Clone, Debug)]
pub struct MaskSample {
    pub at: Point,
    pub value: u16,
    pub inputs: [Contribution; 2],
}

impl Sample {
    pub fn auxiliary_probes(&self) -> usize {
        match &self.sources {
            Sources::MaskedChroma { luma, .. } => luma.len(),
            _ => 0,
        }
    }

    fn matches_mask_values(
        &self,
        frame: &DecodedVideoFrame,
        component: Component,
        visible: Point,
    ) -> bool {
        let Sources::MaskedChroma { luma, .. } = &self.sources else {
            return true;
        };
        // AV2 aligns the top and left crop to the component sampling.
        // Compare against the selected frame independently of cold replay.
        let offset = || {
            let (sx, sy) = self.layout.sampling(component)?;
            let (x, y) = frame.component_point(component, visible)?;
            Some((
                self.coded.0.checked_sub(x)?.checked_mul(1 << sx)?,
                self.coded.1.checked_sub(y)?.checked_mul(1 << sy)?,
            ))
        };
        let Some((left, top)) = offset() else {
            return false;
        };
        luma.iter().all(|point| {
            point
                .at
                .0
                .checked_sub(left)
                .zip(point.at.1.checked_sub(top))
                .and_then(|at| frame.component_sample(Component::Y, at))
                == Some(point.value)
        })
    }
}

#[derive(Clone, Debug)]
pub struct Contribution {
    pub reference: PictureId,
    pub operation: Operation,
    pub reads: Vec<SampleRead>,
}

/// Effective H.266 §8.5.6.6.3 parameters for the selected component and slot.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct VvcWeight {
    pub signalled: bool,
    pub log2_denom: u32,
    pub weight: i32,
    /// Includes the bit-depth shift. The denominator applies before this offset.
    pub offset: i32,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Operation {
    Av2InactiveCopy {
        ref_idx: u8,
        slot: u8,
        source_unit: SubUnitId,
    },
    Av2IntegerTranslation {
        ref_idx: u8,
        slot: u8,
        source_unit: SubUnitId,
        /// The signed MV always uses eighths of a luma sample.
        delta: [i32; 2],
        denominator: u8,
        /// Units per horizontal and vertical chroma sample, respectively.
        #[serde(skip_serializing_if = "Option::is_none")]
        component_denominators: Option<[u8; 2]>,
    },
    Av2AffinePrediction(Av2AffinePrediction),
    Av2CompoundAffine {
        ref_list: u8,
        fractional_bits: u8,
        #[serde(skip_serializing_if = "Option::is_none")]
        wedge_mask: Option<Av2WedgeMask>,
        #[serde(flatten)]
        prediction: Av2AffinePrediction,
    },
    Av2FractionalTranslation(Av2SamplePrediction),
    Av2ScaledTranslation {
        scale: Av2ScaledGrid,
        #[serde(flatten)]
        prediction: Av2SamplePrediction,
    },
    Av2CompoundTranslation {
        /// Ordered AV2 RefFrame index, distinct from the local ref_idx and DPB slot.
        ref_list: u8,
        fractional_bits: u8,
        /// Present only on the inputs that the decoder actually resampled.
        #[serde(skip_serializing_if = "Option::is_none")]
        scale: Option<Av2ScaledGrid>,
        #[serde(flatten)]
        weighting: Option<Av2CompoundWeight>,
        #[serde(flatten)]
        prediction: Av2SamplePrediction,
    },
    VvcSkip(VvcPrediction),
    VvcAmvpNoResidual(VvcPrediction),
}

/// H.266 V4 §§8.5.6.3.2, 8.5.6.3.4. The signed delta and phase
/// use 1/16 luma or 1/32 chroma sample units. Chroma numerators
/// include the horizontal and vertical subsampling factors.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct VvcPrediction {
    pub slice: usize,
    pub list: usize,
    pub slot: u8,
    pub poc: i32,
    pub delta: [i32; 2],
    pub denominator: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hpel_if_idx: Option<u8>,
    pub phase: [u8; 2],
    pub interpolated: i32,
    pub fractional_bits: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<VvcWeight>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Input {
    pub picture: PictureId,
    pub record: FrameId,
    pub producer: DecodeActionId,
    pub component: Component,
    /// Coded destination of a luma operation supplying the chroma mask.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mask_at: Option<Point>,
    #[serde(flatten)]
    pub operation: Operation,
    pub edges: Vec<Edge>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Blend {
    /// AV2 §7.13.3.14, two equal weights before final rounding and clipping.
    EqualAverage,
    /// AV2 §7.13.3.14. The effective weights can also be equal.
    ImplicitMask,
    /// AV2 §7.13.3.28. A luma mask derived from both unrounded inputs.
    DifferenceMask,
    /// AV2 §7.13.3.14, unequal signed weights in sixteenths.
    Cwp,
    /// AV2 §§7.13.3.27, 7.13.3.30. A fixed per-component wedge mask.
    WedgeMask,
    /// H.266 §8.5.6.6.2 (980), applied before rounding and clipping.
    BidirectionalAverage,
}

#[derive(Clone, Debug, Serialize)]
pub struct Node {
    pub depth: u8,
    pub address: RegionAddress,
    pub record: FrameId,
    pub producer: DecodeActionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<DecodeActionId>,
    pub unit: SubUnitId,
    pub bit_depth: u8,
    pub value: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blend: Option<Blend>,
    pub operations: Vec<Input>,
}

pub type Graph = DependencyGraph<Node>;

/// Verify the requested coordinate separately from the decoder's actual
/// source address. Extension is meaningful only when the two differ.
fn matches_translation(coded: Point, delta: [i32; 2], axes: [u8; 2], read: SampleRead) -> bool {
    let [dx, dy] = axes.map(i32::from);
    if delta[0] % dx != 0 || delta[1] % dy != 0 {
        return false;
    }
    let requested = (
        i64::from(coded.0) + i64::from(delta[0] / dx),
        i64::from(coded.1) + i64::from(delta[1] / dy),
    );
    let at = (i64::from(read.at.0), i64::from(read.at.1));
    let extended = read
        .extended_from
        .map(|(x, y)| (i64::from(x), i64::from(y)));
    extended == (requested != at).then_some(requested)
}

impl Node {
    pub fn observe(
        session: &AnalysisSession,
        address: RegionAddress,
        display: Option<DisplayEventId>,
        sample: Sample,
        depth: u8,
    ) -> Result<Self, Link> {
        let graph = session.presentation();
        let producer = |picture| {
            let id = graph.picture(picture).ok_or(Link::MissingIndex)?.producer;
            let action = graph
                .action(id)
                .filter(|a| a.kind == ActionKind::Reconstruct(picture))
                .ok_or(Link::MissingIndex)?;
            let frame = session.frame(action.record).ok_or(Link::MissingIndex)?;
            if frame.is_corrupted || frame.is_error_propagated {
                return Err(Link::Damaged);
            }
            Ok(action)
        };
        let owner = producer(address.picture)?;
        if address.at != sample.coded
            || !owner.units.contains(&sample.unit)
            || display.is_some() != (address.stage == Boundary::Display)
        {
            return Err(Link::InputMismatch);
        }
        let av2_axes = |component| {
            Av2Translation::component_denominators(sample.layout, component)
                .ok_or(Link::InputMismatch)
        };
        let input = |leg: Contribution, mask_at: Option<Point>| {
            let component = if mask_at.is_some() {
                Component::Y
            } else {
                address.component
            };
            let coded = mask_at.unwrap_or(sample.coded);
            let source = producer(leg.reference)?;
            if leg.reference >= address.picture
                || source.track != owner.track
                || leg.reads.is_empty()
                || leg.reads.len() > MAX_INPUT_READS
            {
                return Err(Link::InputMismatch);
            }
            if let Operation::Av2InactiveCopy { source_unit, .. } = leg.operation
                && (source.units.first() != Some(&source_unit)
                    || leg.reads
                        != [SampleRead::new(
                            sample.coded,
                            sample.value,
                            ReadRole::IntegerSample,
                        )])
            {
                return Err(Link::InputMismatch);
            }
            let affine = match leg.operation {
                Operation::Av2AffinePrediction(p) if p.interpolated == i32::from(sample.value) => {
                    Some((p, 0))
                }
                Operation::Av2CompoundAffine {
                    prediction: p,
                    fractional_bits: Av2SamplePrediction::COMPOUND_BITS,
                    ..
                } => Some((p, Av2SamplePrediction::COMPOUND_BITS)),
                Operation::Av2AffinePrediction(_) | Operation::Av2CompoundAffine { .. } => {
                    return Err(Link::InputMismatch);
                }
                _ => None,
            };
            if let Some((p, bits)) = affine
                && (source.units.first() != Some(&p.source_unit)
                    || mask_at.is_some()
                    || !p.matches(
                        sample.coded,
                        av2_axes(component)?,
                        sample.bit_depth,
                        &leg.reads,
                        bits,
                    ))
            {
                return Err(Link::InputMismatch);
            }
            let translation = match leg.operation {
                Operation::Av2IntegerTranslation {
                    source_unit,
                    denominator,
                    component_denominators,
                    ..
                } => Some((source_unit, denominator, component_denominators)),
                Operation::Av2FractionalTranslation(p)
                | Operation::Av2ScaledTranslation { prediction: p, .. }
                | Operation::Av2CompoundTranslation { prediction: p, .. } => {
                    Some((p.source_unit, p.denominator, p.component_denominators))
                }
                _ => None,
            };
            if let Some((source_unit, denominator, component_denominators)) = translation {
                let axes = av2_axes(component)?;
                if source.units.first() != Some(&source_unit)
                    || component_denominators != (component != Component::Y).then_some(axes)
                    || !matches!(sample.bit_depth, 8 | 10)
                    || denominator != Av2Translation::DENOMINATOR
                {
                    return Err(Link::InputMismatch);
                }
                match (leg.operation, leg.reads.as_slice()) {
                    (Operation::Av2IntegerTranslation { delta, .. }, [read])
                        if read.role == ReadRole::IntegerSample
                            && read.value == sample.value
                            && matches_translation(sample.coded, delta, axes, *read) => {}
                    (Operation::Av2FractionalTranslation(op), reads)
                        if op.filter.is_some()
                            && op.interpolated == i32::from(sample.value)
                            && op.matches(sample.coded, axes, sample.bit_depth, reads, None, 0) => {
                    }
                    (Operation::Av2ScaledTranslation { prediction, scale }, reads)
                        if prediction.interpolated == i32::from(sample.value)
                            && prediction.matches(
                                sample.coded,
                                axes,
                                sample.bit_depth,
                                reads,
                                Some(scale),
                                0,
                            ) => {}
                    (
                        Operation::Av2CompoundTranslation {
                            prediction,
                            fractional_bits,
                            scale,
                            ..
                        },
                        reads,
                    ) if fractional_bits == Av2SamplePrediction::COMPOUND_BITS
                        && prediction.matches(
                            coded,
                            axes,
                            sample.bit_depth,
                            reads,
                            scale,
                            fractional_bits,
                        ) => {}
                    _ => return Err(Link::InputMismatch),
                }
            }
            // Only difference masks depend on both luma predictions
            // regardless of their weights. A fixed zero weight excludes
            // its prediction on every plane while preserving each read.
            let excluded = match leg.operation {
                Operation::Av2CompoundAffine {
                    wedge_mask: Some(mask),
                    ..
                } => mask.weight == 0,
                Operation::Av2CompoundTranslation {
                    weighting: Some(weighting),
                    ..
                } => match weighting {
                    Av2CompoundWeight::ImplicitMask(mask) => mask.weight == 0,
                    Av2CompoundWeight::DifferenceMask(mask) => {
                        component != Component::Y && mask.weight == 0
                    }
                    Av2CompoundWeight::WedgeMask(mask) => mask.weight == 0,
                    Av2CompoundWeight::Cwp(_) => false,
                },
                _ => false,
            };
            let edges = leg
                .reads
                .into_iter()
                .map(|read| Edge {
                    link: if excluded || read.role == ReadRole::LoadedOnly {
                        Link::LoadedOnly
                    } else {
                        Link::DepthLimit
                    },
                    read,
                })
                .collect();
            Ok(Input {
                picture: leg.reference,
                record: source.record,
                producer: source.id,
                component,
                mask_at,
                operation: leg.operation,
                edges,
            })
        };
        let (blend, operations) = match sample.sources {
            Sources::Single(Contribution {
                operation:
                    Operation::Av2CompoundTranslation { .. } | Operation::Av2CompoundAffine { .. },
                ..
            }) => return Err(Link::InputMismatch),
            Sources::Single(leg) => (None, vec![input(leg, None)?]),
            Sources::Average(pair)
                if matches!(
                    pair[0].operation,
                    Operation::Av2CompoundTranslation { .. } | Operation::Av2CompoundAffine { .. }
                ) =>
            {
                let blend = Av2SamplePrediction::compound_blend(
                    &pair,
                    sample.coded,
                    av2_axes(address.component)?,
                    sample.bit_depth,
                    sample.value,
                    None,
                )
                .ok_or(Link::InputMismatch)?;
                if matches!(blend, Blend::DifferenceMask) && address.component != Component::Y {
                    return Err(Link::InputMismatch);
                }
                let [a, b] = pair;
                (Some(blend), vec![input(a, None)?, input(b, None)?])
            }
            Sources::MaskedChroma { inputs, luma } => {
                let axes = av2_axes(address.component)?;
                if address.component == Component::Y {
                    return Err(Link::InputMismatch);
                }
                let mask = Av2SamplePrediction::chroma_mask(
                    &inputs,
                    &luma,
                    sample.coded,
                    axes,
                    sample.bit_depth,
                )
                .ok_or(Link::InputMismatch)?;
                let Some(Blend::DifferenceMask) = Av2SamplePrediction::compound_blend(
                    &inputs,
                    sample.coded,
                    axes,
                    sample.bit_depth,
                    sample.value,
                    Some(mask),
                ) else {
                    return Err(Link::InputMismatch);
                };
                let mut operations = Vec::with_capacity(2 + 2 * luma.len());
                for leg in inputs {
                    operations.push(input(leg, None)?);
                }
                for point in luma {
                    for leg in point.inputs {
                        operations.push(input(leg, Some(point.at))?);
                    }
                }
                (Some(Blend::DifferenceMask), operations)
            }
            Sources::Average([a, b]) => {
                let (l0, l1) = match (a.operation, b.operation) {
                    (Operation::VvcSkip(l0), Operation::VvcSkip(l1))
                    | (Operation::VvcAmvpNoResidual(l0), Operation::VvcAmvpNoResidual(l1)) => {
                        (l0, l1)
                    }
                    _ => return Err(Link::InputMismatch),
                };
                if (l0.list, l1.list) != (0, 1)
                    || l0.slice != l1.slice
                    || l0.weight.is_some()
                    || l1.weight.is_some()
                    || l0.denominator != l1.denominator
                    || l0.fractional_bits != l1.fractional_bits
                    || (a.reference == b.reference) != (l0.poc == l1.poc)
                {
                    return Err(Link::InputMismatch);
                }
                (
                    Some(Blend::BidirectionalAverage),
                    vec![input(a, None)?, input(b, None)?],
                )
            }
        };
        let trigger = display
            .map(|id| {
                let event = graph
                    .display(id)
                    .filter(|e| e.target == Ok(address.picture))
                    .ok_or(Link::InputMismatch)?;
                let action = graph
                    .action(event.trigger)
                    .filter(|a| a.track == owner.track)
                    .ok_or(Link::MissingIndex)?;
                let frame = session.frame(action.record).ok_or(Link::MissingIndex)?;
                if frame.is_corrupted || frame.is_error_propagated {
                    return Err(Link::Damaged);
                }
                Ok(event.trigger)
            })
            .transpose()?;
        Ok(Self {
            depth,
            address,
            trigger,
            record: owner.record,
            producer: owner.id,
            unit: sample.unit,
            bit_depth: sample.bit_depth,
            value: sample.value,
            blend,
            operations,
        })
    }
}

impl Graph {
    pub fn from_native(
        session: &AnalysisSession,
        request: Request<'_>,
        frame: &DecodedVideoFrame,
        sample: Sample,
        limits: Limits,
    ) -> DependencyResult<Self> {
        limits.validate()?;
        let Positions::Lock { visible, display } = request.positions else {
            return Err(DependencyError::RevisionMismatch);
        };
        let component = request.component;
        let at = sample.coded;
        let address = RegionAddress {
            picture: request.picture,
            component,
            at,
            stage: if display.is_some() {
                Boundary::Display
            } else {
                Boundary::Reference
            },
        };
        let owner = session
            .presentation()
            .picture(address.picture)
            .and_then(|p| session.presentation().action(p.producer))
            .and_then(|a| session.frame(a.record))
            .ok_or(DependencyError::RevisionMismatch)?;
        if limits.side != 1 {
            return Err(DependencyError::InvalidLimits(limits));
        }
        if sample.auxiliary_probes() >= limits.probes {
            return Err(DependencyError::Region {
                frame: owner.id,
                reason: Link::ProbeLimit,
            });
        }
        if frame
            .picture_hash
            .as_ref()
            .is_some_and(|h| !h.is_verified())
        {
            return Err(DependencyError::Region {
                frame: owner.id,
                reason: Link::Unverified,
            });
        }
        if frame.layout() != sample.layout
            || frame.source_bit_depth() != sample.bit_depth
            || frame.component_at(component, visible.0, visible.1) != Some(sample.value)
            || !sample.matches_mask_values(frame, component, visible)
        {
            return Err(DependencyError::Region {
                frame: owner.id,
                reason: Link::InputMismatch,
            });
        }
        let node = Node::observe(session, address, display, sample, 0).map_err(|reason| {
            DependencyError::Region {
                frame: owner.id,
                reason,
            }
        })?;
        let graph = Self {
            schema: "yams.native-dependencies.v1",
            source_id: session.source_id,
            revision: session.revision,
            source_name: source_name(session),
            source_bytes: session.source.len(),
            track: owner.track_id,
            codec: owner.codec.clone(),
            component,
            layout: frame.layout(),
            locked_visible_luma: visible,
            region: BlockRect {
                x: at.0,
                y: at.1,
                width: 1,
                height: 1,
            },
            limits,
            focused: false,
            roots: vec![Root {
                at,
                link: Link::Node(0),
            }],
            nodes: vec![node],
        };
        graph.json()?;
        Ok(graph)
    }
}
