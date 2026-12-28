//! A verified operation with a single supplying picture. A whole-frame
//! copy has no coded block, residual, or pre-filter prediction to report.
use analyzer_core::{
    AnalysisSession, FrameId, SubUnitId,
    presentation::{ActionKind, DecodeActionId, DisplayEventId, PictureId},
};
use serde::Serialize;

use super::{
    DependencyError, DependencyGraph, DependencyResult, Edge, Limits, Link, Point, ReadRole, Root,
    SampleRead,
    regions::{Boundary, RegionAddress},
    source_name,
};
use crate::{DecodedVideoFrame, PlaneLayout, model::BlockRect, reconstruction::Component};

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

pub type Replay = fn(&AnalysisSession, Request<'_>, &mut dyn FnMut() -> bool) -> Samples;
pub type Samples = Result<Vec<Result<Sample, Link>>, Link>;

#[derive(Clone, Debug)]
pub struct Sample {
    pub unit: SubUnitId,
    pub coded: Point,
    pub bit_depth: u8,
    pub layout: PlaneLayout,
    pub value: u16,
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
    #[serde(flatten)]
    pub operation: Operation,
    pub edges: Vec<Edge>,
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
    pub operations: [Input; 1],
}

pub type Graph = DependencyGraph<Node>;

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
        let source = producer(sample.reference)?;
        if address.at != sample.coded
            || !owner.units.contains(&sample.unit)
            || sample.reference >= address.picture
            || source.track != owner.track
            || sample.reads.is_empty()
            || sample.reads.len() > 64
            || display.is_some() != (address.stage == Boundary::Display)
        {
            return Err(Link::InputMismatch);
        }
        match sample.operation {
            Operation::Av2InactiveCopy { source_unit, .. }
                if source.units.first() != Some(&source_unit)
                    || sample.reads
                        != [SampleRead::new(
                            sample.coded,
                            sample.value,
                            ReadRole::IntegerSample,
                        )] =>
            {
                return Err(Link::InputMismatch);
            }
            _ => {}
        }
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
        let edges = sample
            .reads
            .into_iter()
            .map(|read| Edge {
                link: if read.role == ReadRole::LoadedOnly {
                    Link::LoadedOnly
                } else {
                    Link::DepthLimit
                },
                read,
            })
            .collect();
        Ok(Self {
            depth,
            address,
            trigger,
            record: owner.record,
            producer: owner.id,
            unit: sample.unit,
            bit_depth: sample.bit_depth,
            value: sample.value,
            operations: [Input {
                picture: sample.reference,
                record: source.record,
                producer: source.id,
                component: address.component,
                operation: sample.operation,
                edges,
            }],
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
