//! Decoder observations for one selected position. Read coordinates are on the
//! coded grid of the selected component. Geometry is always in luma samples.

use serde::Serialize;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason, with_context};

use crate::{
    model::{BlockRect, PictureGeometry},
    prediction::{PredictionTrace, Weighting},
    reconstruction::Component,
};
use analyzer_core::{
    AnalysisSession, CodecKind, FrameId, ReferenceError, SourceId, SubUnitId, TrackId,
};

pub mod native;
pub mod regions;

pub type Point = (u32, u32);
pub const MAX_DEPTH: u8 = 3;
pub const MAX_PROBES: usize = 64;

pub type DependencyResult<T> = Result<T, DependencyError>;

/// A replay that failed as a whole. A partial graph keeps per-read outcomes in Link.
#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum DependencyError {
    #[error("Dependency replay cancelled")]
    Cancelled,
    #[error("Dependency trace belongs to a different source revision")]
    RevisionMismatch,
    #[error("Invalid dependency trace limits")]
    InvalidLimits(Limits),
    #[error("Missing selected frame")]
    MissingFrame(FrameId),
    #[error("Damaged dependency root")]
    Damaged(FrameId),
    #[context(from = ReferenceError, diagnostic)]
    #[error("Cannot index the selected picture")]
    Reference,
    #[error("Missing picture index")]
    MissingPicture(FrameId),
    #[error("Cannot verify the selected region sample ({reason:?})")]
    Region { frame: FrameId, reason: Link },
    #[error("Missing owning slice")]
    MissingSlice(SubUnitId),
    #[error("{detail}")]
    Reconstruction {
        frame: FrameId,
        detail: &'static str,
    },
    #[error("{detail}")]
    Filters {
        frame: FrameId,
        detail: &'static str,
    },
    #[error("Selected sample outside the visible picture")]
    OutsidePicture(Point),
    #[error("Cannot follow this dependency input")]
    InvalidInput(InputIndex),
    #[error("Missing dependency parent")]
    MissingParent(usize),
    #[error("Dependency graph exceeds its byte limit ({bytes} bytes, limit {limit})")]
    ByteLimit { bytes: usize, limit: usize },
    #[context]
    #[error("Cannot encode dependency graph")]
    Json,
}

impl Diagnostic for DependencyError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Cancelled => reason!("dependency.cancelled"),
            Self::RevisionMismatch => reason!("dependency.revision"),
            Self::InvalidLimits(limits) => reason!(
                "dependency.limits",
                side = limits.side,
                depth = limits.depth,
                probes = limits.probes,
                bytes = limits.bytes
            ),
            Self::MissingFrame(id) => reason!("dependency.missing_frame", frame_id = id.0),
            Self::Damaged(id) => reason!("dependency.damaged", frame_id = id.0),
            Self::Reference(source) => source.diagnostic_or("dependency.reference"),
            Self::MissingPicture(id) => reason!("dependency.picture", frame_id = id.0),
            Self::Region { frame, .. } => {
                reason!("dependency.unverified_region", frame_id = frame.0)
            }
            Self::MissingSlice(id) => reason!("dependency.slice", unit_id = id.0),
            Self::Reconstruction { frame, .. } => {
                reason!("dependency.reconstruction", frame_id = frame.0)
            }
            Self::Filters { frame, .. } => reason!("dependency.filters", frame_id = frame.0),
            Self::OutsidePicture((x, y)) => reason!("dependency.outside_picture", x = *x, y = *y),
            Self::InvalidInput(input) => reason!(
                "dependency.input",
                node = input.node,
                operation = input.operation,
                edge = input.edge
            ),
            Self::MissingParent(node) => reason!("dependency.parent", node = *node),
            Self::ByteLimit { bytes, limit } => {
                reason!("dependency.byte_limit", bytes = *bytes, limit = *limit)
            }
            Self::Json(source) => source.diagnostic_or("analyzer.dependency_json"),
        })
    }
}

/// Identifies a read even when several taps map to the same coded sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputIndex {
    pub node: usize,
    pub operation: usize,
    pub edge: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SampleInputs {
    pub geometry: PictureGeometry,
    pub planes: [PlaneInputs; 3],
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaneInputs {
    pub groups: Vec<InputGroup>,
    /// The first unverified operation. Other observations are still useful.
    pub issue: Option<&'static str>,
}

/// A logical kernel input. Reads of the same extended sample remain distinct
/// so the original coordinates, tap coefficients and list identities survive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InputGroup {
    #[serde(flatten)]
    pub kind: InputKind,
    pub reads: Vec<SampleRead>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum InputKind {
    /// The unweighted interpolation result. HEVC retains its signed internal
    /// precision until the two lists are combined. AVC clips at each half pel.
    Inter {
        list: usize,
        slot: usize,
        frame: FrameId,
        /// A same-picture block copy reads reconstructed samples before filtering.
        before_filter: bool,
        geometry: PictureGeometry,
        motion_qpel: [i16; 2],
        phase: [u8; 2],
        denominator: u8,
        interpolated: i32,
        fractional_bits: u8,
    },
    /// Neighbors actually gathered for a block, before unavailable positions
    /// are substituted. No external read is invented for a synthetic default.
    Intra {
        block: BlockRect,
        mode: u8,
        default_value: Option<u16>,
    },
    /// The edge's input lane or segment, immediately before this invocation.
    /// Order is monotonically increasing within a component of one picture.
    Deblock {
        vertical: bool,
        edge: Point,
        order: u64,
        strength: u8,
        before: u16,
        after: u16,
    },
    Sao {
        edge_class: Option<u8>,
        offset: i16,
        before: u16,
        after: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SampleRead {
    pub at: Point,
    pub value: u16,
    /// Present only when the requested location required edge extension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended_from: Option<(i32, i32)>,
    pub role: ReadRole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadRole {
    /// Separable kernel coefficients, in the order horizontal, vertical.
    Fir([i16; 2]),
    /// An interpolator may average two independently rounded and clipped predictions.
    IntegerSample,
    HorizontalTap(i16),
    VerticalTap(i16),
    DiagonalTap([i16; 2]),
    SharedRow([i16; 2]),
    /// A zero-weight input or intermediate discarded by the chosen phase.
    LoadedOnly,
    Top,
    Left,
    Corner,
    /// A deblocking decision can depend on an entire lane or segment.
    Kernel,
    SaoNeighbor,
    /// AV1 Filter Intra reads the previous group before the residual add.
    PriorPrediction,
    Center,
}

impl SampleRead {
    pub fn new(at: Point, value: u16, role: ReadRole) -> Self {
        Self {
            at,
            value,
            role,
            extended_from: None,
        }
    }
}

/// Only the operations preceding this boundary can be followed. Intra reads
/// use the pre-filter plane. Reference samples use the final DPB picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    PreFilter,
    BeforeEdge(u64),
    Deblocked,
    Output,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct Address {
    pub frame: FrameId,
    pub at: Point,
    pub stage: Stage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    Node(usize),
    /// Part of the same point's reconstruction/filter chain.
    Local,
    LoadedOnly,
    /// The user chose a different branch for single-input replay.
    Deferred,
    // A frontier reserves enough bytes for any final link. Replacing
    // one with a node index or explicit stop can only shrink the JSON.
    #[serde(rename = "depth_limit_reached")]
    DepthLimit,
    ByteLimit,
    #[serde(rename = "probe_limit_reached")]
    ProbeLimit,
    OutsideCrop,
    MissingReference,
    Damaged,
    ReplayLimit,
    MissingIndex,
    DecodeFailed,
    PredictionFailed,
    NoReconstruction,
    NoFilters,
    Unverified,
    InputMismatch,
}

impl Link {
    pub fn incomplete(self) -> bool {
        !matches!(
            self,
            Self::Node(_) | Self::Local | Self::LoadedOnly | Self::Deferred
        )
    }

    pub fn can_follow(self, depth: u8) -> bool {
        depth < MAX_DEPTH
            && matches!(
                self,
                Self::DepthLimit | Self::ProbeLimit | Self::ByteLimit | Self::Deferred
            )
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Edge {
    #[serde(flatten)]
    pub read: SampleRead,
    pub link: Link,
}

#[derive(Clone, Debug, Serialize)]
pub struct Operation {
    #[serde(flatten)]
    pub kind: InputKind,
    pub input_stage: Stage,
    pub edges: Vec<Edge>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Observation {
    pub depth: u8,
    pub address: Address,
    pub poc: i64,
    pub slice: SubUnitId,
    /// When available, locate the coded block inside its owning unit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::prediction::UnitOrigin>,
    /// Half-open range of the owning slice in the analyzed source.
    pub slice_bytes: std::ops::Range<usize>,
    pub geometry: PictureGeometry,
    pub bit_depth: u8,
    pub weighting: Option<Weighting>,
    pub predictor: Option<u16>,
    pub residual: Option<i32>,
    pub pre_filter: u16,
    /// Native value at the requested boundary, before any preview conversion.
    pub value: u16,
    pub operations: Vec<Operation>,
    pub issue: Option<&'static str>,
}

impl Observation {
    pub fn from_trace(
        session: &AnalysisSession,
        trace: &PredictionTrace,
        component: Component,
        stage: Stage,
        depth: u8,
    ) -> DependencyResult<Self> {
        if session.source_id != trace.source_id
            || (session.revision != trace.revision && !session.extends_revision(trace.revision))
        {
            return Err(DependencyError::RevisionMismatch);
        }
        let picture = session.picture_references(trace.frame).ok_or_else(|| {
            match session.reference_error(trace.frame) {
                Some(error) => error.clone().into(),
                None => DependencyError::MissingPicture(trace.frame),
            }
        })?;
        let source = picture
            .slices
            .get(trace.block.slice_index)
            .filter(|s| s.sub_unit_id == trace.slice)
            .ok_or(DependencyError::MissingSlice(trace.slice))?;
        let slice = session
            .sub_unit(trace.slice)
            .filter(|s| session.presentation().reconstruction_record(s) == trace.frame)
            .ok_or(DependencyError::MissingSlice(trace.slice))?;
        let c = component as usize;
        let layout = trace.reconstruction.layout;
        let local = layout
            .point(component, trace.coded)
            .ok_or(DependencyError::OutsidePicture(trace.coded))?;
        let at = trace
            .component_sample(component)
            .ok_or(DependencyError::OutsidePicture(trace.coded))?;
        let reconstruction = |detail| DependencyError::Reconstruction {
            frame: trace.frame,
            detail,
        };
        let block = trace.reconstruction.planes[c]
            .as_ref()
            .map_err(|&e| reconstruction(e))?;
        let (dx, dy) = (
            local.0.wrapping_sub(block.rect.x),
            local.1.wrapping_sub(block.rect.y),
        );
        if dx >= block.rect.width || dy >= block.rect.height {
            return Err(reconstruction(
                "Selected sample outside the reconstructed block",
            ));
        }
        let index = (dy * block.rect.width + dx) as usize;
        let pre_filter = block.pre_filter[index];
        let plane = &trace.inputs.planes[c];
        let mut value = pre_filter;
        let mut operations = Vec::new();
        for group in &plane.groups {
            let input_stage = match group.kind {
                InputKind::Inter {
                    before_filter: true,
                    ..
                } => Stage::PreFilter,
                InputKind::Inter { .. } => Stage::Output,
                InputKind::Intra { .. } => Stage::PreFilter,
                InputKind::Deblock { order, after, .. } => {
                    if stage == Stage::PreFilter
                        || matches!(stage, Stage::BeforeEdge(limit) if order >= limit)
                    {
                        continue;
                    }
                    value = after;
                    Stage::BeforeEdge(order)
                }
                InputKind::Sao { after, .. } => {
                    if stage != Stage::Output {
                        continue;
                    }
                    value = after;
                    Stage::Deblocked
                }
            };
            let geometry = match group.kind {
                InputKind::Inter { geometry, .. } => geometry,
                _ => trace.inputs.geometry,
            };
            let edges = group
                .reads
                .iter()
                .map(|&read| {
                    let link = if read.role == ReadRole::LoadedOnly {
                        Link::LoadedOnly
                    } else if read.at == at
                        && matches!(
                            group.kind,
                            InputKind::Deblock { .. } | InputKind::Sao { .. }
                        )
                    {
                        Link::Local
                    } else if plane.issue.is_some() {
                        Link::Unverified
                    } else if layout
                        .visible_luma(component, geometry.crop, read.at)
                        .is_none()
                    {
                        Link::OutsideCrop
                    } else {
                        Link::DepthLimit
                    };
                    Edge { read, link }
                })
                .collect();
            operations.push(Operation {
                kind: group.kind,
                input_stage,
                edges,
            });
        }
        if matches!(stage, Stage::Output | Stage::Deblocked) {
            let filters = |detail| DependencyError::Filters {
                frame: trace.frame,
                detail,
            };
            let region = &trace.filters.as_ref().map_err(|&e| filters(e))?.planes[c];
            let i = region
                .index_at(local)
                .ok_or_else(|| filters("Missing verified native sample"))?;
            value = if stage == Stage::Output {
                region.output()[i]
            } else {
                region.deblocked[i]
            };
        }
        let predicted = block.source.has_predictor();
        Ok(Self {
            depth,
            address: Address {
                frame: trace.frame,
                at,
                stage,
            },
            poc: source.field.as_ref().map_or(picture.poc, |f| f.poc),
            slice: trace.slice,
            origin: trace.origin.clone(),
            slice_bytes: slice.byte_range.clone(),
            geometry: trace.inputs.geometry,
            bit_depth: trace.reconstruction.bit_depth,
            weighting: trace
                .unit
                .motion
                .iter()
                .any(Option::is_some)
                .then_some(trace.unit.weighting),
            predictor: predicted.then(|| block.predictor[index]),
            residual: predicted.then(|| block.residual[index]),
            pre_filter,
            value,
            operations,
            issue: plane.issue,
        })
    }

    pub fn source(&self, op: &Operation, read: SampleRead) -> (Address, PictureGeometry) {
        let (frame, geometry) = match op.kind {
            InputKind::Inter {
                frame, geometry, ..
            } => (frame, geometry),
            _ => (self.address.frame, self.geometry),
        };
        (
            Address {
                frame,
                at: read.at,
                stage: op.input_stage,
            },
            geometry,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Limits {
    pub side: u32,
    /// Zero retains direct inputs without launching another replay.
    pub depth: u8,
    pub bytes: usize,
    pub probes: usize,
}

impl Limits {
    pub fn validate(self) -> DependencyResult<()> {
        if !matches!(self.side, 1 | 2 | 4)
            || self.depth > MAX_DEPTH
            || !(1..=MAX_PROBES).contains(&self.probes)
            || !(1024..=1024 * 1024).contains(&self.bytes)
        {
            return Err(DependencyError::InvalidLimits(self));
        }
        Ok(())
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            side: 1,
            depth: 0,
            bytes: 128 * 1024,
            probes: 24,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Root {
    pub at: Point,
    pub link: Link,
}

/// Stable node indices are local to this immutable recording snapshot. No
/// source buffers, decoder pointers, filesystem paths or GOPs are retained.
#[derive(Clone, Debug, Serialize)]
pub struct DependencyGraph<N = Observation> {
    pub schema: &'static str,
    pub source_id: SourceId,
    pub revision: u64,
    pub source_name: String,
    pub source_bytes: usize,
    pub track: TrackId,
    pub codec: CodecKind,
    pub component: Component,
    pub layout: crate::PlaneLayout,
    pub locked_visible_luma: Point,
    pub region: BlockRect,
    pub limits: Limits,
    /// Single-input replay retains the lock and the chosen chain of inputs.
    pub focused: bool,
    pub roots: Vec<Root>,
    pub nodes: Vec<N>,
}

fn source_name(session: &AnalysisSession) -> String {
    session
        .name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .take(160)
        .collect()
}

impl DependencyGraph {
    pub fn start(
        session: &AnalysisSession,
        trace: &PredictionTrace,
        component: Component,
        limits: Limits,
    ) -> DependencyResult<Self> {
        limits.validate()?;
        let frame = session
            .frame(trace.frame)
            .ok_or(DependencyError::MissingFrame(trace.frame))?;
        if frame.is_corrupted || frame.is_error_propagated {
            return Err(DependencyError::Damaged(trace.frame));
        }
        let lock = Observation::from_trace(session, trace, component, Stage::Output, 0)?;
        let crop = lock.geometry.crop;
        let layout = trace.reconstruction.layout;
        let BlockRect {
            x: left,
            y: top,
            width: w,
            height: h,
        } = layout
            .window(component, crop)
            .ok_or(DependencyError::OutsidePicture(lock.address.at))?;
        let side = limits.side.min(w).min(h);
        if side == 0
            || layout
                .visible_luma(component, crop, lock.address.at)
                .is_none()
        {
            return Err(DependencyError::OutsidePicture(lock.address.at));
        }
        let origin = |v: u32, start, n| v.saturating_sub(side / 2).clamp(start, start + (n - side));
        let (u, v) = lock.address.at;
        let region = BlockRect {
            x: origin(u, left, w),
            y: origin(v, top, h),
            width: side,
            height: side,
        };
        let mut roots = vec![Root {
            at: (u, v),
            link: Link::Node(0),
        }];
        for y in region.y..region.y + side {
            for x in region.x..region.x + side {
                if (x, y) != (u, v) {
                    roots.push(Root {
                        at: (x, y),
                        link: Link::ProbeLimit,
                    });
                }
            }
        }
        let graph = Self {
            schema: "yams.pixel-dependencies.v1",
            source_id: session.source_id,
            revision: session.revision,
            source_name: source_name(session),
            source_bytes: session.source.len(),
            track: frame.track_id,
            codec: frame.codec.clone(),
            component,
            layout,
            locked_visible_luma: trace.visible,
            region,
            limits,
            focused: false,
            roots,
            nodes: vec![lock],
        };
        graph.json()?;
        Ok(graph)
    }

    /// Keep the requested sample's verified ancestry and the original lock.
    /// A 2-D filter can have more taps than the entire probe budget. A focused
    /// replay should still be able to inspect the last tap without replaying
    /// its siblings. The last retained node owns the requested read.
    pub fn branch(&self, input: InputIndex) -> DependencyResult<Self> {
        let invalid = || DependencyError::InvalidInput(input);
        let node = self.nodes.get(input.node).ok_or_else(invalid)?;
        let edge = node
            .operations
            .get(input.operation)
            .and_then(|op| op.edges.get(input.edge))
            .ok_or_else(invalid)?;
        if node.issue.is_some() || !edge.link.can_follow(node.depth) {
            return Err(invalid());
        }
        let mut chain = vec![input.node];
        let mut id = input.node;
        while self.nodes[id].depth > 0 {
            let depth = self.nodes[id].depth - 1;
            id = self.nodes[..id]
                .iter()
                .position(|parent| {
                    parent.depth == depth
                        && parent
                            .operations
                            .iter()
                            .flat_map(|op| &op.edges)
                            .any(|e| e.link == Link::Node(id))
                })
                .ok_or(DependencyError::MissingParent(id))?;
            chain.push(id);
        }
        if id != 0 {
            chain.push(0);
        }
        let mut graph = self.clone();
        graph.focused = true;
        graph.limits.depth = MAX_DEPTH;
        graph.nodes = graph
            .nodes
            .into_iter()
            .enumerate()
            .filter_map(|(i, node)| chain.contains(&i).then_some(node))
            .collect();
        // A focused replay includes the original lock and sometimes a
        // second region root. Reserve a probe for the requested edge too.
        graph.limits.probes = graph.limits.probes.max(graph.nodes.len() + 1);
        let remap = |link: Link| match link {
            Link::Node(i) => chain
                .iter()
                .rev()
                .position(|&old| old == i)
                .map_or(Link::Deferred, Link::Node),
            Link::DepthLimit | Link::ProbeLimit | Link::ByteLimit => Link::Deferred,
            other => other,
        };
        for root in &mut graph.roots {
            root.link = remap(root.link);
        }
        for node in &mut graph.nodes {
            for edge in node.operations.iter_mut().flat_map(|op| &mut op.edges) {
                edge.link = remap(edge.link);
            }
        }
        Ok(graph)
    }
}

impl<N: Serialize> DependencyGraph<N> {
    pub fn belongs_to(&self, session: &AnalysisSession) -> bool {
        self.source_id == session.source_id
            && (self.revision == session.revision || session.extends_revision(self.revision))
    }

    /// A node and all its outgoing frontiers either fit together or leave
    /// the last exportable graph intact.
    pub fn try_push(&mut self, node: N) -> DependencyResult<Link> {
        let index = self.nodes.len();
        self.nodes.push(node);
        let checked = self.fits_budget();
        if !matches!(checked, Ok(true)) {
            self.nodes.pop();
        }
        Ok(if checked? {
            Link::Node(index)
        } else {
            Link::ByteLimit
        })
    }

    fn encode(&self) -> DependencyResult<Vec<u8>> {
        serde_json::to_vec(self).ctx(DependencyError::Json, |_| {
            frame!(
                "analyzer.dependency_json",
                roots = self.roots.len(),
                nodes = self.nodes.len()
            )
        })
    }

    /// Replay may truncate only a successfully encoded graph.
    pub fn fits_budget(&self) -> DependencyResult<bool> {
        Ok(self.encode()?.len() <= self.limits.bytes)
    }

    pub fn json(&self) -> DependencyResult<Vec<u8>> {
        let bytes = self.encode()?;
        if bytes.len() > self.limits.bytes {
            return Err(DependencyError::ByteLimit {
                bytes: bytes.len(),
                limit: self.limits.bytes,
            });
        }
        Ok(bytes)
    }
}
