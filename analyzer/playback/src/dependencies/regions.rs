//! Dependencies for codecs whose references are picture slots. A producer
//! may not have a display event. Filter and film-grain values are reported
//! as boundaries, never invented as additional prediction reads.

use analyzer_core::{
    AnalysisSession, FrameId,
    presentation::{ActionKind, DecodeActionId, PictureId},
};
use serde::Serialize;

use super::{
    DependencyError, DependencyGraph, DependencyResult, Edge, Limits, Link, Point, ReadRole, Root,
    SampleRead, source_name,
};
use crate::{
    DecodedVideoFrame,
    model::BlockRect,
    prediction::{TracePoint, UnitOrigin},
    reconstruction::Component,
    regions::{Displacement, EvidenceError, RegionSource, SampleEvidence},
};

pub type RegionGraph = DependencyGraph<RegionNode>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Boundary {
    /// A previous Filter Intra group, before adding the coded residual.
    Prediction,
    /// Coded samples, including intra block copy and chroma from luma.
    PreFilter,
    /// Final reference at output resolution, before any display-only grain.
    Reference,
    Display,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct RegionAddress {
    pub picture: PictureId,
    pub component: Component,
    pub at: Point,
    pub stage: Boundary,
}

#[derive(Clone, Debug, Serialize)]
pub struct RegionInput {
    pub picture: PictureId,
    pub component: Component,
    pub prediction: Option<u16>,
    pub motion: Option<Displacement>,
    pub defaults: Vec<(ReadRole, u16)>,
    pub edges: Vec<Edge>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RegionNode {
    pub depth: u8,
    pub address: RegionAddress,
    /// This record owns the reconstruction, even on a redisplay.
    pub record: FrameId,
    pub producer: DecodeActionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<DecodeActionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<UnitOrigin>,
    pub coded: Point,
    pub bit_depth: u8,
    pub predictor: u16,
    pub residual: i32,
    pub pre_filter: u16,
    pub value: u16,
    pub operations: Vec<RegionInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<EvidenceError>,
}

fn coordinate(rect: BlockRect, index: usize) -> Option<Point> {
    let i = u32::try_from(index).ok()?;
    if rect.width == 0 || i / rect.width >= rect.height {
        return None;
    }
    Some((
        rect.x.checked_add(i % rect.width)?,
        rect.y.checked_add(i / rect.width)?,
    ))
}

impl RegionNode {
    pub fn source(&self, op: &RegionInput, read: SampleRead) -> RegionAddress {
        let stage = if read.role == ReadRole::PriorPrediction {
            Boundary::Prediction
        } else if op.picture == self.address.picture {
            Boundary::PreFilter
        } else {
            Boundary::Reference
        };
        RegionAddress {
            picture: op.picture,
            component: op.component,
            at: read.at,
            stage,
        }
    }

    pub fn observe(
        session: &AnalysisSession,
        source: RegionSource,
        address: RegionAddress,
        depth: u8,
        origin: Option<UnitOrigin>,
        sample: &SampleEvidence,
    ) -> Result<Self, Link> {
        let index = session.presentation();
        let picture = index.picture(address.picture).ok_or(Link::MissingIndex)?;
        let action = index.action(picture.producer).ok_or(Link::MissingIndex)?;
        if source.source_id != session.source_id
            || (source.revision != session.revision && !session.extends_revision(source.revision))
            || source.picture != address.picture
            || source.trigger.is_some() != (address.stage == Boundary::Display)
            || action.kind != ActionKind::Reconstruct(address.picture)
            || origin
                .as_ref()
                .is_some_and(|o| o.source_id != source.source_id || !action.units.contains(&o.unit))
        {
            return Err(Link::InputMismatch);
        }
        let i = sample.selected;
        let block = &sample.block;
        let coded = coordinate(block.rect, i).ok_or(Link::OutsideCrop)?;
        let predictor = *block.predictor.get(i).ok_or(Link::NoReconstruction)?;
        let residual = *block.residual.get(i).ok_or(Link::NoReconstruction)?;
        let pre_filter = *block.pre_filter.get(i).ok_or(Link::NoReconstruction)?;
        let (at, value) = match address.stage {
            Boundary::Prediction => (coded, predictor),
            Boundary::PreFilter => (coded, pre_filter),
            Boundary::Reference | Boundary::Display => {
                let output = match &sample.resampling {
                    Some(s) => coordinate(s.rect, s.selected).ok_or(Link::OutsideCrop)?,
                    None => coded,
                };
                let value = match sample.stages.iter().enumerate().next_back() {
                    Some((j, stage)) => *stage
                        .values
                        .get(sample.stage_grid(j).1)
                        .ok_or(Link::NoFilters)?,
                    None => pre_filter,
                };
                (output, value)
            }
        };
        if at != address.at {
            return Err(Link::InputMismatch);
        }
        let operations = sample
            .inputs
            .iter()
            .map(|input| {
                let edges = input
                    .reads
                    .iter()
                    .map(|&read| Edge {
                        read,
                        link: if sample.input_error.is_some() {
                            Link::Unverified
                        } else if read.role == ReadRole::LoadedOnly {
                            Link::LoadedOnly
                        } else {
                            Link::DepthLimit
                        },
                    })
                    .collect();
                RegionInput {
                    picture: input.picture.unwrap_or(address.picture),
                    component: input.component,
                    prediction: input.prediction,
                    motion: input.motion,
                    defaults: input.defaults.clone(),
                    edges,
                }
            })
            .collect();
        Ok(Self {
            depth,
            address,
            record: action.record,
            producer: action.id,
            trigger: source.trigger,
            bit_depth: source.bit_depth,
            origin,
            coded,
            predictor,
            residual,
            pre_filter,
            value,
            operations,
            issue: sample.input_error,
        })
    }
}

impl RegionGraph {
    /// Start from the already verified displayed sample. All further reads
    /// must go to producer maps and can never be assigned to this display.
    pub fn from_region(
        session: &AnalysisSession,
        id: FrameId,
        frame: &DecodedVideoFrame,
        point: TracePoint,
        sample: &SampleEvidence,
        limits: Limits,
    ) -> DependencyResult<(Self, RegionSource)> {
        limits.validate()?;
        if limits.side != 1 {
            return Err(DependencyError::InvalidLimits(limits));
        }
        let target = session.frame(id).ok_or(DependencyError::MissingFrame(id))?;
        if target.is_corrupted || target.is_error_propagated || frame.block_error.is_some() {
            return Err(DependencyError::Damaged(id));
        }
        let probe = frame
            .blocks
            .as_ref()
            .and_then(|b| b.regions())
            .ok_or(DependencyError::MissingPicture(id))?;
        let source = probe
            .dependency_source()
            .ok_or(DependencyError::MissingPicture(id))?;
        let index = session.presentation();
        let displayed = source
            .trigger
            .and_then(|t| index.action(t))
            .filter(|a| a.record == id)
            .and_then(|a| a.display)
            .and_then(|d| index.display(d))
            .and_then(|d| d.target.ok());
        if displayed != Some(source.picture)
            || source.bit_depth != frame.source_bit_depth()
            || frame.pts_ms != target.pts_ms
            || probe.plane_layout() != frame.layout()
        {
            return Err(DependencyError::RevisionMismatch);
        }
        let TracePoint { component, visible } = point;
        let at = frame
            .component_point(component, visible)
            .ok_or(DependencyError::OutsidePicture(visible))?;
        let address = RegionAddress {
            picture: source.picture,
            component,
            at,
            stage: Boundary::Display,
        };
        let node = RegionNode::observe(session, source, address, 0, probe.origin(visible), sample)
            .map_err(|reason| DependencyError::Region { frame: id, reason })?;
        if frame.component_at(component, visible.0, visible.1) != Some(node.value) {
            return Err(DependencyError::Reconstruction {
                frame: id,
                detail: "Selected sample disagrees with the displayed picture",
            });
        }
        let graph = Self {
            schema: "yams.region-dependencies.v1",
            source_id: session.source_id,
            revision: session.revision,
            source_name: source_name(session),
            source_bytes: session.source.len(),
            track: target.track_id,
            codec: target.codec.clone(),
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
        Ok((graph, source))
    }
}
