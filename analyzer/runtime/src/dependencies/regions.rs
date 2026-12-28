//! Follow actual predictor inputs on the producer timeline. Only one
//! producer map is retained across probes. The result contains no pictures.
use std::{collections::HashMap, mem::size_of_val};

use analyzer_core::{
    AnalysisSession, FrameId,
    presentation::{ActionKind, PictureId},
};
use analyzer_playback::{
    BlockMap, DecodedVideoFrame, PredictionError,
    dependencies::{
        DependencyError, DependencyResult, InputIndex, Limits, Link, Point,
        regions::{Boundary, RegionAddress, RegionGraph, RegionNode},
    },
    prediction::TracePoint,
    regions::{
        AlphaRunEvidence, EvidenceError, ProducerCapture, ProducerReplay, RegionProbe,
        SampleEvidence,
    },
};

use super::{Batches, Probes};

/// A dependency limit or failure does not invalidate the verified point.
#[derive(Debug)]
pub struct RegionTrace {
    pub sample: SampleEvidence,
    pub graph: Option<DependencyResult<RegionGraph>>,
    /// Interactive workbenches also request native alpha at the locked
    /// point. Failure to explain it never replaces the colour observation.
    pub alpha: Option<Result<AlphaRunEvidence, PredictionError>>,
}

/// A separate path for run-coded opacity. A retained alpha plane alone
/// does not imply that its compressed representation can be replayed.
pub fn probe_alpha(
    session: &AnalysisSession,
    id: FrameId,
    frame: &DecodedVideoFrame,
    point: Point,
    mut cancelled: impl FnMut() -> bool,
) -> Option<Result<AlphaRunEvidence, PredictionError>> {
    let replay = frame.blocks.as_ref()?.regions()?.alpha_replay()?;
    Some(replay(session, id, frame, point, &mut cancelled))
}

/// Shared worker entry point for the inspector and the CLI. Avoid a replay
/// for retained samples and never start a dependency scan implicitly.
pub fn probe_region(
    session: &AnalysisSession,
    id: FrameId,
    frame: &DecodedVideoFrame,
    point: TracePoint,
    limits: Option<Limits>,
    cancelled: impl Fn() -> bool,
) -> Result<RegionTrace, PredictionError> {
    let TracePoint { visible, component } = point;
    if frame.component_point(component, visible).is_none() {
        return Err("Sample is outside the requested plane".into());
    }
    let probe = frame
        .blocks
        .as_ref()
        .and_then(|b| b.regions())
        .ok_or("No region observations for this picture")?;
    if probe.plane_layout() != frame.layout() {
        return Err(EvidenceError::Unverified.into());
    }
    let source = probe.dependency_source();
    if let Some(display) = source {
        let target = session.frame(id).ok_or(EvidenceError::Unverified)?;
        if target.is_corrupted
            || target.is_error_propagated
            || frame.block_error.is_some()
            || !display.matches_display(session, target, frame)
        {
            return Err(EvidenceError::Unverified.into());
        }
    }
    // One cancellation observed inside a point or producer replay cancels the
    // enclosing graph. Never publish that probe as a failed reference.
    let interrupted = std::cell::Cell::new(false);
    let mut stop = || {
        interrupted.set(interrupted.get() || cancelled());
        interrupted.get()
    };
    if stop() {
        return Err(PredictionError::Cancelled);
    }
    let sample = match probe.sample(visible, component) {
        Ok(evidence) => evidence,
        Err(error @ (EvidenceError::NotCaptured | EvidenceError::Budget)) => {
            let replay = probe.sample_replay().ok_or(error)?;
            let result = replay(session, id, frame, visible, component, &mut stop);
            if interrupted.get() {
                return Err(PredictionError::Cancelled);
            }
            result?
        }
        Err(error) => return Err(error.into()),
    };
    if source.is_some()
        && sample.output_value() != frame.component_at(component, visible.0, visible.1)
    {
        return Err(EvidenceError::Unverified.into());
    }
    let graph = limits
        .filter(|_| source.is_some())
        .map(|limits| trace_region(session, id, frame, point, &sample, limits, stop));
    if stop() {
        return Err(PredictionError::Cancelled);
    }
    Ok(RegionTrace {
        sample,
        graph,
        alpha: None,
    })
}

fn trace_region(
    session: &AnalysisSession,
    id: FrameId,
    frame: &DecodedVideoFrame,
    point: TracePoint,
    sample: &SampleEvidence,
    limits: Limits,
    cancelled: impl Fn() -> bool,
) -> DependencyResult<RegionGraph> {
    if cancelled() {
        return Err(DependencyError::Cancelled);
    }
    let (graph, source) = RegionGraph::from_region(session, id, frame, point, sample, limits)?;
    expand(session, graph, source.replay, cancelled)
}

fn read_at(graph: &RegionGraph, i: InputIndex) -> (RegionAddress, u16) {
    let node = &graph.nodes[i.node];
    let op = &node.operations[i.operation];
    let read = op.edges[i.edge].read;
    (node.source(op, read), read.value)
}

fn expand(
    session: &AnalysisSession,
    mut graph: RegionGraph,
    replay: ProducerReplay,
    cancelled: impl Fn() -> bool,
) -> DependencyResult<RegionGraph> {
    let limits = graph.limits;
    let mut probes = Probes::new(limits.probes, graph.nodes.iter().map(|n| n.address));
    let mut map = Producer {
        session,
        replay,
        cancelled: &cancelled,
        cached: None,
    };
    let mut first = 0;
    for _ in 0..limits.depth {
        let end = graph.nodes.len();
        if first == end {
            break;
        }
        let mut batches = Batches::new();
        for (index, node) in graph.nodes.iter().enumerate().skip(first) {
            for (operation, input) in node.operations.iter().enumerate() {
                for (edge, tap) in input.edges.iter().enumerate() {
                    if tap.link == Link::DepthLimit {
                        batches.push(
                            input.picture,
                            InputIndex {
                                node: index,
                                operation,
                                edge,
                            },
                        );
                    }
                }
            }
        }
        for group in batches.items {
            let mut prepared = CapturedReads::new(limits.bytes);
            let mut inputs = group.into_iter();
            while let Some(input) = inputs.next() {
                if cancelled() {
                    return Err(DependencyError::Cancelled);
                }
                let (address, expected) = read_at(&graph, input);
                let depth = graph.nodes[input.node].depth + 1;
                let link = if let Some(link) = probes.claim(address) {
                    match link {
                        Link::Node(i) if graph.nodes[i].value != expected => Link::InputMismatch,
                        _ => link,
                    }
                } else {
                    let observed = if let Some(node) = prepared.nodes.remove(&address) {
                        Ok(node)
                    } else {
                        // Keep the original order for claiming probes, verifying
                        // values and committing nodes, including at either limit.
                        let upcoming = inputs
                            .as_slice()
                            .iter()
                            .take(probes.remaining)
                            .map(|&i| read_at(&graph, i).0)
                            .filter(|a| !probes.visited.contains_key(a));
                        map.observe(&graph, address, depth, upcoming, &mut prepared)
                    };
                    if cancelled() {
                        return Err(DependencyError::Cancelled);
                    }
                    let link = match observed {
                        Ok(sample) if sample.value != expected => Link::InputMismatch,
                        Ok(sample) => graph.try_push(sample)?,
                        Err(reason) => reason,
                    };
                    probes.complete(address, link)
                };
                graph.nodes[input.node].operations[input.operation].edges[input.edge].link = link;
            }
        }
        first = end;
    }
    if cancelled() {
        return Err(DependencyError::Cancelled);
    }
    Ok(graph)
}

// Short-lived projections from a single picture and depth. Charge the
// payloads cumulatively against a separate allowance the size of the graph.
// A cache miss never changes which reads are eligible for replay.
struct CapturedReads {
    nodes: HashMap<RegionAddress, RegionNode>,
    remaining: usize,
}

impl CapturedReads {
    fn new(bytes: usize) -> Self {
        Self {
            nodes: HashMap::new(),
            remaining: bytes,
        }
    }

    fn retain(&mut self, node: RegionNode) -> bool {
        let mut bytes = size_of_val(&node) + size_of_val(node.operations.as_slice());
        for op in &node.operations {
            bytes += size_of_val(op.edges.as_slice()) + size_of_val(op.defaults.as_slice());
        }
        let Some(left) = self.remaining.checked_sub(bytes) else {
            return false;
        };
        self.remaining = left;
        self.nodes.insert(node.address, node);
        true
    }
}

struct Producer<'a, F> {
    session: &'a AnalysisSession,
    replay: ProducerReplay,
    cancelled: &'a F,
    cached: Option<(PictureId, BlockMap)>,
}

fn failure(error: EvidenceError) -> Link {
    match error {
        EvidenceError::OutsidePicture => Link::OutsideCrop,
        EvidenceError::MissingReference => Link::MissingReference,
        EvidenceError::Budget => Link::ReplayLimit,
        EvidenceError::NotCaptured => Link::NoReconstruction,
        EvidenceError::Unverified => Link::Unverified,
    }
}

impl<F: Fn() -> bool> Producer<'_, F> {
    fn load(&mut self, picture: PictureId, capture: ProducerCapture) -> Result<(), Link> {
        self.cached = None;
        let map =
            (self.replay)(self.session, picture, capture, &mut self.cancelled).map_err(|err| {
                match err {
                    PredictionError::Replay(e) if e.is_replay_limit() => Link::ReplayLimit,
                    PredictionError::Evidence(reason) => failure(reason),
                    _ => Link::DecodeFailed,
                }
            })?;
        let source = map
            .regions()
            .and_then(|r| r.dependency_source())
            .ok_or(Link::NoReconstruction)?;
        if source.picture != picture
            || source.trigger.is_some()
            || source.source_id != self.session.source_id
            || source.revision != self.session.revision
        {
            return Err(Link::InputMismatch);
        }
        self.cached = Some((picture, map));
        Ok(())
    }

    fn position(&self, address: RegionAddress) -> Result<(&dyn RegionProbe, Point, Point), Link> {
        let (_, map) = self.cached.as_ref().ok_or(Link::MissingIndex)?;
        let probe = map.regions().ok_or(Link::NoReconstruction)?;
        let output = match address.stage {
            Boundary::Prediction | Boundary::PreFilter => probe
                .output_point(address.component, address.at)
                .ok_or(Link::OutsideCrop)?,
            Boundary::Reference => address.at,
            Boundary::Display => return Err(Link::Unverified),
        };
        let visible = probe
            .plane_layout()
            .visible_luma(address.component, map.picture_geometry().crop, output)
            .ok_or(Link::OutsideCrop)?;
        Ok((probe, visible, output))
    }

    fn observe(
        &mut self,
        graph: &RegionGraph,
        address: RegionAddress,
        depth: u8,
        upcoming: impl Iterator<Item = RegionAddress>,
        prepared: &mut CapturedReads,
    ) -> Result<RegionNode, Link> {
        let index = self.session.presentation();
        let producer = index
            .picture(address.picture)
            .and_then(|p| index.action(p.producer))
            .ok_or(Link::MissingIndex)?;
        let frame = self
            .session
            .frame(producer.record)
            .ok_or(Link::MissingReference)?;
        if producer.kind != ActionKind::Reconstruct(address.picture)
            || frame.track_id != graph.track
            || frame.codec != graph.codec
        {
            return Err(Link::InputMismatch);
        }
        if frame.is_corrupted || frame.is_error_propagated {
            return Err(Link::Damaged);
        }
        if self
            .cached
            .as_ref()
            .is_none_or(|(id, _)| *id != address.picture)
        {
            self.load(address.picture, ProducerCapture::Samples)?;
        }
        let (probe, visible, at) = self.position(address)?;
        let (probe, sample, focused) = match probe.sample(visible, address.component) {
            Ok(sample) => (probe, sample, false),
            Err(EvidenceError::Budget | EvidenceError::NotCaptured) => {
                self.load(
                    address.picture,
                    ProducerCapture::Point {
                        component: address.component,
                        at,
                    },
                )?;
                let (probe, point, output) = self.position(address)?;
                if output != at || point != visible {
                    return Err(Link::InputMismatch);
                }
                (
                    probe,
                    probe.sample(visible, address.component).map_err(failure)?,
                    true,
                )
            }
            Err(reason) => return Err(failure(reason)),
        };
        let source = probe.dependency_source().ok_or(Link::NoReconstruction)?;
        if source.bit_depth != graph.nodes[0].bit_depth {
            return Err(Link::InputMismatch);
        }
        let project = |address: RegionAddress, point, sample: &SampleEvidence| {
            RegionNode::observe(
                self.session,
                source,
                address,
                depth,
                probe.origin(TracePoint {
                    visible: point,
                    component: address.component,
                }),
                sample,
            )
        };
        let current = project(address, visible, &sample)?;
        if focused {
            // Intra prediction can alternate between the top and left borders.
            // Before another replay replaces the transform, retain just the
            // requested observations it already contains, never another map.
            for next in upcoming {
                if (self.cancelled)() {
                    break;
                }
                if next == address
                    || next.picture != address.picture
                    || next.component != address.component
                    || prepared.nodes.contains_key(&next)
                {
                    continue;
                }
                // A miss here is speculative. The ordinary path above still
                // handles it at its own turn, including all typed failures.
                if let Ok((_, point, _)) = self.position(next)
                    && let Ok(sample) = probe.sample(point, next.component)
                    && let Ok(node) = project(next, point, &sample)
                    && !prepared.retain(node)
                {
                    break;
                }
            }
        }
        Ok(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_decode::{DecodeState, VideoDecoder, playback};
    use analyzer_inputs::Inputs;
    use analyzer_playback::{dependencies::MAX_DEPTH, reconstruction::Component};
    use std::cell::Cell;

    const AV1: &[u8] = include_bytes!("../../../decode/tests/av1-ref.ivf");
    const VP9: &[u8] = include_bytes!("../../../decode/tests/vp9-refs.ivf");

    fn display(data: &'static [u8], id: FrameId) -> (AnalysisSession, DecodedVideoFrame) {
        let session = Inputs::from_bytes("test.ivf", data.into(), None).unwrap();
        let DecodeState::Ready(frame) = playback().video().decode_frame(&session, id) else {
            panic!("Missing display")
        };
        (session, frame)
    }

    fn trace(data: &'static [u8], record: u32, point: TracePoint, depth: u8) -> RegionGraph {
        let id = FrameId(record);
        let (session, frame) = display(data, id);
        let graph = probe_region(
            &session,
            id,
            &frame,
            point,
            Some(Limits {
                depth,
                ..Limits::default()
            }),
            || false,
        )
        .unwrap()
        .graph
        .unwrap()
        .unwrap();
        assert!(graph.belongs_to(&session));
        assert!(graph.nodes.len() <= graph.limits.probes);
        assert!(graph.json().unwrap().len() <= graph.limits.bytes);
        for node in &graph.nodes {
            assert!(node.depth <= depth);
            for op in &node.operations {
                for edge in &op.edges {
                    if let Link::Node(i) = edge.link {
                        let target = &graph.nodes[i];
                        assert_eq!(target.address, node.source(op, edge.read));
                        assert_eq!(target.value, edge.read.value);
                        assert!(target.trigger.is_none());
                    } else {
                        assert!(
                            matches!(
                                edge.link,
                                Link::DepthLimit | Link::ProbeLimit | Link::LoadedOnly
                            ),
                            "{:?}",
                            edge.link
                        );
                    }
                }
            }
        }
        graph
    }

    #[test]
    fn alternating_intra_reads_reuse_each_captured_transform_in_original_order() {
        // Simulate a picture over the full capture budget on a small real
        // VP9 stream. Its 4x4 DC predictor alternates between two transforms.
        fn sparse(
            session: &AnalysisSession,
            picture: PictureId,
            request: ProducerCapture,
            stop: &mut dyn FnMut() -> bool,
        ) -> Result<BlockMap, PredictionError> {
            let capture = match request {
                ProducerCapture::Samples => ProducerCapture::Point {
                    component: Component::Y,
                    at: (0, 0),
                },
                ProducerCapture::Point {
                    at: (56, 31) | (55, 32),
                    ..
                } => request,
                _ => panic!("replayed a transform already captured: {request:?}"),
            };
            let DecodeState::Ready(frame) = playback().video().decode_frame(session, FrameId(0))
            else {
                panic!("missing display")
            };
            let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
            (probe.dependency_source().unwrap().replay)(session, picture, capture, stop)
        }

        let id = FrameId(0);
        let (session, frame) = display(VP9, id);
        let point = (56, 32).into();
        let sample = probe_region(&session, id, &frame, point, None, || false)
            .unwrap()
            .sample;
        assert_eq!(sample.inputs[0].reads.len(), 8);
        for probes in [1, 2, 3, 5, 9] {
            let limits = Limits {
                depth: 1,
                probes,
                ..Limits::default()
            };
            let (graph, source) =
                RegionGraph::from_region(&session, id, &frame, point, &sample, limits).unwrap();
            let full = expand(&session, graph.clone(), source.replay, || false).unwrap();
            let focused = expand(&session, graph, sparse, || false).unwrap();
            assert_eq!(full.nodes.len(), probes);
            assert_eq!(focused.json().unwrap(), full.json().unwrap());
        }
        // A prepared read must still match the value measured at the consumer.
        let mut damaged = sample;
        damaged.inputs[0].reads[2].value ^= 1;
        let limits = Limits {
            depth: 1,
            ..Limits::default()
        };
        let (graph, _) =
            RegionGraph::from_region(&session, id, &frame, point, &damaged, limits).unwrap();
        let focused = expand(&session, graph, sparse, || false).unwrap();
        assert_eq!(
            focused.nodes[0].operations[0].edges[2].link,
            Link::InputMismatch
        );
        let mut tiny = CapturedReads::new(size_of::<RegionNode>());
        assert!(!tiny.retain(focused.nodes[0].clone()));
        assert!(tiny.nodes.is_empty());
    }

    #[test]
    fn follows_the_hidden_picture_and_stops_at_each_native_boundary() {
        let graph = trace(AV1, 1, (81, 66).into(), 3);
        let root = &graph.nodes[0];
        assert_eq!(
            (root.predictor, root.residual, root.pre_filter, root.value),
            (72, 43, 115, 114)
        );
        assert_eq!(graph.nodes[2].address.picture, PictureId(4));
        assert_eq!(graph.nodes[2].value, 82);
        assert!(graph.nodes.iter().any(|n| n.depth == 3));
        let vp8 = trace(
            include_bytes!("../../../decode/tests/vp8-altref.ivf"),
            2,
            (80, 16).into(),
            2,
        );
        assert_eq!(
            (vp8.nodes[1].address.picture, vp8.nodes[1].record),
            (PictureId(1), FrameId(1))
        );
        assert_eq!(vp8.nodes[1].address.stage, Boundary::Reference);
        assert_eq!(vp8.nodes[2].address.stage, Boundary::PreFilter);
        let again = trace(AV1, 8, (83, 43).into(), 2);
        assert_eq!(again.nodes[0].address.picture, PictureId(2));
        assert_ne!(again.nodes[0].record, FrameId(8));
        assert_ne!(again.nodes[0].trigger, Some(again.nodes[0].producer));
    }

    #[test]
    fn film_grain_never_enters_the_reference_and_superres_neighbors_stay_coded() {
        let grain = include_bytes!("../../../decode/tests/av1-grain.ivf");
        let graph = trace(grain, 1, (8, 8).into(), 1);
        let source = &graph.nodes[1];
        assert_eq!(source.address.stage, Boundary::Reference);
        assert_eq!(source.address.at, (8, 8));
        assert_eq!(source.value, 48);
        assert_eq!(
            display(grain, FrameId(0))
                .1
                .component_at(Component::Y, 8, 8),
            Some(49)
        );
        let sr = trace(
            include_bytes!("../../../decode/tests/av1-sr.ivf"),
            0,
            (105, 41).into(),
            2,
        );
        assert_ne!(sr.nodes[0].coded, sr.nodes[0].address.at);
        assert_eq!(sr.nodes[1].address.at, sr.nodes[1].coded);
        assert_eq!(sr.nodes[1].address.stage, Boundary::PreFilter);
    }

    #[test]
    fn chroma_from_luma_switches_plane_and_keeps_each_read_at_the_probe_limit() {
        let root = TracePoint {
            visible: (49, 2),
            component: Component::Cb,
        };
        let graph = trace(AV1, 0, root, 1);
        assert_eq!(graph.nodes[0].operations[1].edges.len(), 256);
        assert_eq!(graph.nodes.len(), graph.limits.probes);
        assert!(
            graph
                .nodes
                .iter()
                .any(|n| n.address.component == Component::Y
                    && n.address.stage == Boundary::PreFilter)
        );
        assert!(
            graph.nodes[0].operations[1]
                .edges
                .iter()
                .any(|e| e.link == Link::ProbeLimit)
        );
        let projected = analyzer_app::project_region_dependencies(&graph);
        assert_eq!(projected.steps.len(), graph.nodes.len());
        assert_eq!(projected.notices.len(), 1);
    }

    #[test]
    fn av1_origins_follow_the_component_transform_on_display_and_producer_replay() {
        let id = FrameId(2);
        let (session, frame) = display(AV1, id);
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        let mut producer = Producer {
            session: &session,
            replay: probe.dependency_source().unwrap().replay,
            cancelled: &|| false,
            cached: None,
        };
        // The small Y partitions use different arithmetic decisions. The
        // chroma transform at (8, 8) belongs to a leaf with no physical bits.
        for (component, visible, expected) in [
            (Component::Y, (48, 32), Some(329..335)),
            (Component::Cb, (48, 32), Some(351..364)),
            (Component::Cr, (48, 32), Some(351..364)),
            (Component::Cb, (8, 8), None),
            (Component::Cr, (8, 8), None),
        ] {
            let point = TracePoint { visible, component };
            let trace = probe_region(&session, id, &frame, point, Some(Limits::default()), || {
                false
            })
            .unwrap();
            let graph = trace.graph.unwrap().unwrap();
            let root = &graph.nodes[0];
            assert_eq!(root.origin.as_ref().map(|o| o.bits.clone()), expected);
            let address = RegionAddress {
                stage: Boundary::Reference,
                ..root.address
            };
            let node = producer
                .observe(
                    &graph,
                    address,
                    1,
                    std::iter::empty(),
                    &mut CapturedReads::new(graph.limits.bytes),
                )
                .unwrap();
            assert_eq!(node.origin, root.origin);
        }
    }

    #[test]
    fn cancellation_is_distinct_from_missing_sample_evidence() {
        let id = FrameId(1);
        let (session, frame) = display(VP9, id);
        let DecodeState::Ready(scan) = playback().video().decode_for_scan(&session, id, || false).0
        else {
            panic!("Missing scan picture")
        };
        for (picture, cancel_at, limits) in [
            (&frame, 0, true),
            (&frame, 1, true),
            (&frame, 3, true),
            (&scan, 1, false),
            (&scan, 1, true),
            (&scan, 3, true),
        ] {
            let calls = Cell::new(0);
            let response = probe_region(
                &session,
                id,
                picture,
                (80, 64).into(),
                limits.then_some(Limits {
                    depth: 1,
                    ..Limits::default()
                }),
                || {
                    let call = calls.get();
                    calls.set(call + 1);
                    call == cancel_at
                },
            );
            assert!(
                matches!(response, Err(PredictionError::Cancelled)),
                "cancel at {cancel_at}, got {response:?}"
            );
        }
    }

    #[test]
    fn retained_samples_cannot_cross_sources_or_display_actions_without_a_graph() {
        let id = FrameId(1);
        let (session, mut frame) = display(VP9, id);
        let (other, _) = display(VP9, id);
        let point = (80, 64).into();
        assert!(probe_region(&session, id, &frame, point, None, || false).is_ok());
        for (source, record) in [(&other, id), (&session, FrameId(2))] {
            assert!(matches!(
                probe_region(source, record, &frame, point, None, || false),
                Err(PredictionError::Evidence(EvidenceError::Unverified))
            ));
        }
        // Keep the map and action but substitute different native planes.
        let (_, next) = display(VP9, FrameId(2));
        let at = (0..frame.height())
            .flat_map(|y| (0..frame.width()).map(move |x| (x, y)))
            .find(|&(x, y)| {
                frame.component_at(Component::Y, x, y) != next.component_at(Component::Y, x, y)
            })
            .unwrap();
        frame.planes = next.planes;
        assert!(matches!(
            probe_region(&session, id, &frame, at.into(), None, || false),
            Err(PredictionError::Evidence(EvidenceError::Unverified))
        ));
    }

    #[test]
    fn stops_before_unbudgeted_replay_and_only_publishes_verifiable_edges() {
        let id = FrameId(1);
        let (s, frame) = display(VP9, id);
        let point = (80, 64).into();
        let sample = probe_region(&s, id, &frame, point, None, || false)
            .unwrap()
            .sample;
        let limits = Limits {
            depth: 1,
            ..Limits::default()
        };
        let direct = trace_region(
            &s,
            id,
            &frame,
            point,
            &sample,
            Limits { depth: 0, ..limits },
            || false,
        )
        .unwrap();
        let bytes = direct.json().unwrap().len().max(1024) + 80;
        let short = trace_region(
            &s,
            id,
            &frame,
            point,
            &sample,
            Limits { bytes, ..limits },
            || false,
        )
        .unwrap();
        assert!(short.json().unwrap().len() <= bytes);
        assert_eq!(short.nodes.len(), 1);
        assert_eq!(short.nodes[0].operations[0].edges[0].link, Link::ByteLimit);
        let mut damaged = sample.clone();
        damaged.inputs[0].reads[0].value ^= 1;
        let checked = trace_region(&s, id, &frame, point, &damaged, limits, || false).unwrap();
        assert_eq!(
            checked.nodes[0].operations[0].edges[0].link,
            Link::InputMismatch
        );
        assert!(matches!(
            checked.nodes[0].operations[1].edges[0].link,
            Link::Node(_)
        ));
        let (other, _) = display(VP9, id);
        assert!(matches!(
            trace_region(&other, id, &frame, point, &sample, limits, || false),
            Err(DependencyError::RevisionMismatch)
        ));
        let count = Cell::new(0);
        assert!(matches!(
            trace_region(&s, id, &frame, point, &sample, limits, || {
                count.set(count.get() + 1);
                count.get() > 5
            }),
            Err(DependencyError::Cancelled)
        ));
        assert!(matches!(
            trace_region(
                &s,
                id,
                &frame,
                point,
                &sample,
                Limits {
                    depth: MAX_DEPTH + 1,
                    ..limits
                },
                || false
            ),
            Err(DependencyError::InvalidLimits(_))
        ));
    }
}
