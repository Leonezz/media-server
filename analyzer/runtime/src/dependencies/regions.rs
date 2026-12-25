//! Follow actual predictor inputs on the producer timeline. Only one
//! producer map is retained across probes. The result contains no pictures.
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
    regions::{EvidenceError, ProducerCapture, ProducerReplay, RegionProbe, SampleEvidence},
};

use super::{Batches, Probes};

/// A dependency limit or failure does not invalidate the verified point.
#[derive(Debug)]
pub struct RegionTrace {
    pub sample: SampleEvidence,
    pub graph: Option<DependencyResult<RegionGraph>>,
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
    // One cancellation observed inside a producer replay also cancels the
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
            replay(session, id, frame, visible, component, &mut stop)?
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
    Ok(RegionTrace { sample, graph })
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
    let (mut graph, source) = RegionGraph::from_region(session, id, frame, point, sample, limits)?;
    let mut probes = Probes::new(limits.probes, graph.nodes.iter().map(|n| n.address));
    let mut map = Producer {
        session,
        replay: source.replay,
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
            for input in group {
                if cancelled() {
                    return Err(DependencyError::Cancelled);
                }
                let node = &graph.nodes[input.node];
                let op = &node.operations[input.operation];
                let read = op.edges[input.edge].read;
                let address = node.source(op, read);
                let depth = node.depth + 1;
                let link = if let Some(link) = probes.claim(address) {
                    match link {
                        Link::Node(i) if graph.nodes[i].value != read.value => Link::InputMismatch,
                        _ => link,
                    }
                } else {
                    let observed = map.observe(&graph, address, depth);
                    if cancelled() {
                        return Err(DependencyError::Cancelled);
                    }
                    let link = match observed {
                        Ok(sample) if sample.value != read.value => Link::InputMismatch,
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
        let (probe, sample) = match probe.sample(visible, address.component) {
            Ok(sample) => (probe, sample),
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
                )
            }
            Err(reason) => return Err(failure(reason)),
        };
        let source = probe.dependency_source().ok_or(Link::NoReconstruction)?;
        if source.bit_depth != graph.nodes[0].bit_depth {
            return Err(Link::InputMismatch);
        }
        RegionNode::observe(
            self.session,
            source,
            address,
            depth,
            probe.origin(visible),
            &sample,
        )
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
    fn cancellation_is_distinct_from_missing_sample_evidence() {
        let id = FrameId(1);
        let (session, frame) = display(VP9, id);
        for cancel_at in [0, 1, 3] {
            let calls = Cell::new(0);
            let response = probe_region(
                &session,
                id,
                &frame,
                (80, 64).into(),
                Some(Limits {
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
                "cancel at {cancel_at}"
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
