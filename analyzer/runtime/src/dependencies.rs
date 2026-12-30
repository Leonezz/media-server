//! Bounded traversal of verified sample reads. Work is limited separately
//! by replay count, depth, coded picture prerequisites and exported bytes.

use std::{collections::HashMap, hash::Hash};

mod native;
mod regions;
pub use native::trace_native;
pub use regions::{RegionTrace, probe_region};

use analyzer_core::{AnalysisSession, FrameId, model::PictureGeometry};
use analyzer_playback::{DecodeState, DecodedVideoFrame, VideoCursor};
use analyzer_playback::{
    dependencies::{
        Address, DependencyError, DependencyGraph, DependencyResult, InputIndex, Limits, Link,
        Observation, Stage,
    },
    prediction::PredictionTrace,
    reconstruction::Component,
};

use crate::reference_scan::{ScanStatus, replay_picture};

/// A cache entry represents a verified source position, not an input tap.
/// Different taps can still disagree with the value of that same position.
struct Probes<A> {
    visited: HashMap<A, Link>,
    remaining: usize,
    full: bool,
}

impl<A: Copy + Eq + Hash> Probes<A> {
    fn new(limit: usize, roots: impl ExactSizeIterator<Item = A>) -> Self {
        let remaining = limit.saturating_sub(roots.len());
        let visited: HashMap<_, _> = roots.enumerate().map(|(i, a)| (a, Link::Node(i))).collect();
        Self {
            remaining,
            visited,
            full: false,
        }
    }

    /// None grants one replay. Existing nodes can be used after either limit.
    fn claim(&mut self, address: A) -> Option<Link> {
        if let Some(link) = self.visited.get(&address) {
            return Some(*link);
        }
        if self.full {
            return Some(Link::ByteLimit);
        }
        if self.remaining == 0 {
            return Some(Link::ProbeLimit);
        }
        self.remaining -= 1;
        None
    }

    fn complete(&mut self, address: A, link: Link) -> Link {
        self.full |= link == Link::ByteLimit;
        // A different edge can supply a valid expected value and crop.
        if !matches!(link, Link::InputMismatch | Link::OutsideCrop) {
            self.visited.insert(address, link);
        }
        link
    }
}

/// Group taps by the actual source in first-use order. Keep repeated reads
/// (including edge extension) even though their probes may be shared.
struct Batches<K> {
    slots: HashMap<K, usize>,
    items: Vec<Vec<InputIndex>>,
}

impl<K: Eq + Hash> Batches<K> {
    fn new() -> Self {
        Self {
            slots: HashMap::new(),
            items: Vec::new(),
        }
    }
    fn push(&mut self, group: K, input: InputIndex) {
        let index = *self.slots.entry(group).or_insert_with(|| {
            self.items.push(Vec::new());
            self.items.len() - 1
        });
        self.items[index].push(input);
    }
}

struct Traversal<'a, F> {
    session: &'a AnalysisSession,
    graph: DependencyGraph,
    cancelled: F,
    // One ordinary frame supplies independent verification for all probes
    // in this picture. No picture buffers are retained by the graph.
    verified: Option<(FrameId, Result<DecodedVideoFrame, Link>)>,
    decoder: VideoCursor,
    probes: Probes<Address>,
}

pub fn trace_dependencies(
    playback: analyzer_playback::Playback,
    session: &AnalysisSession,
    lock: &PredictionTrace,
    component: Component,
    limits: Limits,
    cancelled: impl Fn() -> bool,
) -> DependencyResult<DependencyGraph> {
    let graph = DependencyGraph::start(session, lock, component, limits)?;
    let root = graph.nodes[0].address;
    let geometry = graph.nodes[0].geometry;
    let mut job = Traversal::new(playback, session, graph, cancelled);
    // Probe the lock first, then the rest of the region before expanding
    // anything. Every requested root has an explicit outcome even on a limit.
    for i in 1..job.graph.roots.len() {
        let address = Address {
            at: job.graph.roots[i].at,
            ..root
        };
        job.graph.roots[i].link = job.resolve(address, geometry, 0, None)?;
    }
    let mut first = 0;
    for _ in 0..limits.depth {
        let end = job.graph.nodes.len();
        if first == end {
            break;
        }
        // Keep breadth-first depths and deterministic first-use order. All
        // reads of one frame share a verified picture and pre-picture DPB.
        for batch in job.batches(first..end)? {
            for input in batch {
                job.follow(input)?;
            }
        }
        first = end;
    }
    job.check_cancelled()?;
    Ok(job.graph)
}

/// Expand exactly one chosen edge. The prior graph stays immutable so the
/// workbench can return to the full scan without another decoder replay.
pub fn trace_input(
    playback: analyzer_playback::Playback,
    session: &AnalysisSession,
    base: &DependencyGraph,
    input: InputIndex,
    cancelled: impl Fn() -> bool,
) -> DependencyResult<DependencyGraph> {
    if !base.belongs_to(session) {
        return Err(DependencyError::RevisionMismatch);
    }
    let graph = base.branch(input)?;
    let input = InputIndex {
        node: graph.nodes.len() - 1,
        ..input
    };
    let mut job = Traversal::new(playback, session, graph, cancelled);
    job.follow(input)?;
    job.check_cancelled()?;
    // Unlike a full traversal's frontier, "deferred" may be shorter than
    // the final stop reason. Even "byte_limit" costs two more bytes.
    if !job.graph.fits_budget()? {
        job.set_link(input, Link::ByteLimit);
        if !job.graph.fits_budget()? {
            job.set_link(input, Link::Deferred);
            job.graph.json()?;
        }
    }
    Ok(job.graph)
}

impl<'a, F: Fn() -> bool> Traversal<'a, F> {
    fn new(
        playback: analyzer_playback::Playback,
        session: &'a AnalysisSession,
        graph: DependencyGraph,
        cancelled: F,
    ) -> Self {
        Self {
            session,
            cancelled,
            decoder: playback.video(),
            verified: None,
            probes: Probes::new(graph.limits.probes, graph.nodes.iter().map(|n| n.address)),
            graph,
        }
    }

    fn batches(&self, nodes: std::ops::Range<usize>) -> DependencyResult<Vec<Vec<InputIndex>>> {
        let mut batches = Batches::new();
        for i in nodes {
            self.check_cancelled()?;
            let node = &self.graph.nodes[i];
            if node.issue.is_some() {
                continue;
            }
            for (operation, op) in node.operations.iter().enumerate() {
                for (edge, e) in op.edges.iter().enumerate() {
                    if e.link != Link::DepthLimit {
                        continue;
                    }
                    let frame = node.source(op, e.read).0.frame;
                    batches.push(
                        frame,
                        InputIndex {
                            node: i,
                            operation,
                            edge,
                        },
                    );
                }
            }
        }
        Ok(batches.items)
    }

    fn set_link(&mut self, input: InputIndex, link: Link) {
        self.graph.nodes[input.node].operations[input.operation].edges[input.edge].link = link;
    }

    fn follow(&mut self, input: InputIndex) -> DependencyResult<()> {
        let node = &self.graph.nodes[input.node];
        let depth = node.depth + 1;
        let op = &node.operations[input.operation];
        let read = op.edges[input.edge].read;
        let (target, geometry) = node.source(op, read);
        // Reserve the exact candidate node index when following a deferred
        // read. A full scan already reserved space for every terminal link.
        if self.graph.focused {
            self.set_link(input, Link::Node(self.graph.nodes.len()));
        }
        let link = self.resolve(target, geometry, depth, Some(read.value))?;
        self.set_link(input, link);
        Ok(())
    }

    fn check_cancelled(&self) -> DependencyResult<()> {
        if (self.cancelled)() {
            Err(DependencyError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn resolve(
        &mut self,
        address: Address,
        geometry: PictureGeometry,
        depth: u8,
        expected: Option<u16>,
    ) -> DependencyResult<Link> {
        self.check_cancelled()?;
        let link = if let Some(link) = self.probes.claim(address) {
            link
        } else {
            let result = self.observe(address, geometry, depth);
            self.check_cancelled()?;
            let link = match result {
                Ok(node) if expected.is_some_and(|v| node.value != v) => Link::InputMismatch,
                Ok(node) => self.graph.try_push(node)?,
                Err(reason) => reason,
            };
            self.probes.complete(address, link)
        };
        if let Link::Node(id) = link {
            let node = &self.graph.nodes[id];
            if node.geometry != geometry || expected.is_some_and(|v| node.value != v) {
                return Ok(Link::InputMismatch);
            }
        }
        Ok(link)
    }

    fn observe(
        &mut self,
        address: Address,
        geometry: PictureGeometry,
        depth: u8,
    ) -> Result<Observation, Link> {
        let component = self.graph.component;
        let id = address.frame;
        self.graph
            .layout
            .visible_luma(component, geometry.crop, address.at)
            .ok_or(Link::OutsideCrop)?;
        let frame = self.session.frame(id).ok_or(Link::MissingReference)?;
        if frame.track_id != self.graph.track || frame.codec != self.graph.codec {
            return Err(Link::InputMismatch);
        }
        if self.verified.as_ref().is_none_or(|(last, _)| *last != id) {
            replay_picture(self.session, id).map_err(|status| match status {
                ScanStatus::Damaged => Link::Damaged,
                ScanStatus::ReplayLimit => Link::ReplayLimit,
                ScanStatus::MissingReferences => Link::MissingReference,
                _ => Link::MissingIndex,
            })?;
            self.verified = None;
            // Release the instrumented DPB before a cold seek in the ordinary decoder.
            self.decoder = self.decoder.playback().video();
            let state = self.decoder.playback().video().decode_cancellable(
                self.session,
                id,
                &self.cancelled,
            );
            let image = match state {
                DecodeState::Ready(image) => Ok(image),
                DecodeState::CorruptedBestEffort { .. } => Err(Link::Damaged),
                DecodeState::Undecodable { .. } => Err(Link::DecodeFailed),
            };
            self.verified = Some((id, image));
        }
        let (_, preview) = self.verified.as_ref().ok_or(Link::DecodeFailed)?;
        let preview = preview.as_ref().map_err(|&reason| reason)?;
        if preview.layout() != self.graph.layout
            || preview
                .blocks
                .as_ref()
                .is_some_and(|m| m.picture_geometry() != geometry)
        {
            return Err(Link::InputMismatch);
        }
        let point = preview
            .visible_luma(component, geometry.crop, address.at)
            .ok_or(Link::OutsideCrop)?;
        let trace = self
            .decoder
            .trace_prediction(
                self.session,
                id,
                preview,
                analyzer_playback::prediction::TracePoint {
                    visible: point,
                    component,
                },
                &self.cancelled,
            )
            .map_err(|_| Link::PredictionFailed)?;
        if trace.reconstruction.planes[component as usize].is_err() {
            return Err(Link::NoReconstruction);
        }
        if address.stage != Stage::PreFilter && trace.filters.is_err() {
            return Err(Link::NoFilters);
        }
        let node = Observation::from_trace(self.session, &trace, component, address.stage, depth)
            .map_err(|_| Link::InputMismatch)?;
        if node.address != address
            || node.geometry != geometry
            || node.bit_depth != self.graph.nodes[0].bit_depth
        {
            return Err(Link::InputMismatch);
        }
        Ok(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::project_dependencies;
    use analyzer_core::ByteSource;
    use analyzer_decode::VideoDecoder;
    use analyzer_playback::dependencies::InputKind;
    use std::{cell::Cell, sync::Arc};

    fn fixture(id: u32, point: (u32, u32)) -> (AnalysisSession, PredictionTrace) {
        let bytes = include_bytes!("../../decode/tests/translation.h265");
        let input = ByteSource::from_bytes("translation.h265", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(input, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let id = FrameId(id);
        let state = analyzer_decode::playback()
            .video()
            .decode_frame(&session, id);
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, state.frame().unwrap(), point, || false)
            .unwrap();
        (session, trace)
    }

    #[test]
    fn field_chroma_roots_replay_physical_samples_in_both_grids() {
        let bytes = include_bytes!("../../../codec/h264/tests/fixtures/mbaff-direct-temporal.264");
        let input = ByteSource::from_bytes("fields.264", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(input, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == analyzer_core::FrameKind::VideoKey)
            .unwrap()
            .id;
        let playback = analyzer_decode::playback();
        let mut cursor = playback.video();
        let state = cursor.decode_frame(&session, id);
        let frame = state.frame().unwrap();
        for y in [6, 7] {
            let trace = cursor
                .trace_prediction(&session, id, frame, (32, y), || false)
                .unwrap();
            let component = Component::Cb;
            let graph = trace_dependencies(
                playback,
                &session,
                &trace,
                component,
                Limits {
                    side: 4,
                    ..Limits::default()
                },
                || false,
            )
            .unwrap();
            assert_eq!(graph.nodes[0].address.at, (16, 2 + y % 2));
            assert_eq!(graph.roots.len(), 16);
            for root in &graph.roots {
                let Link::Node(i) = root.link else {
                    panic!("unverified root {root:?}")
                };
                let node = &graph.nodes[i];
                assert_eq!(node.address.at, root.at);
                assert_eq!(Some(node.value), frame.component_sample(component, root.at));
            }
        }
    }

    #[test]
    fn current_picture_chroma_reaches_each_unfiltered_tap_without_a_frame_cycle() {
        let bytes = include_bytes!("../../../codec/hevc/tests/fixtures/scc-ibc-delay.h265");
        let input = ByteSource::from_bytes("copy.h265", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(input, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| session.picture_references(f.id).is_some())
            .unwrap()
            .id;
        assert!(
            !session
                .reference_dependents(id)
                .iter()
                .any(|&other| other == id)
        );
        let mut cursor = analyzer_decode::playback().video();
        let state = cursor.decode_frame(&session, id);
        let trace = cursor
            .trace_prediction(&session, id, state.frame().unwrap(), (0, 24), || false)
            .unwrap();
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Cb,
            Limits {
                depth: 1,
                probes: 8,
                ..Limits::default()
            },
            || false,
        )
        .unwrap();
        let copy = &graph.nodes[0].operations[0];
        assert_eq!(copy.edges.len(), 4);
        for edge in &copy.edges {
            let Link::Node(index) = edge.link else {
                panic!("unresolved copy tap {edge:?}")
            };
            let tap = &graph.nodes[index];
            assert_eq!(
                tap.address,
                Address {
                    frame: id,
                    at: edge.read.at,
                    stage: Stage::PreFilter
                }
            );
            assert_eq!(tap.value, edge.read.value);
        }
    }

    #[test]
    fn traversal_follows_active_slots_and_stops_at_pre_filter_for_intra() {
        let (session, trace) = fixture(5, (32, 32));
        let limits = Limits {
            depth: 2,
            probes: 10,
            ..Limits::default()
        };
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Y,
            limits,
            || false,
        )
        .unwrap();
        let root = &graph.nodes[0];
        assert_eq!(root.poc, 2);
        assert_eq!(
            root.slice_bytes,
            session.sub_unit(trace.slice).unwrap().byte_range
        );
        let inter = &root.operations[0];
        assert!(matches!(
            inter.kind,
            InputKind::Inter {
                list: 0,
                slot: 1,
                frame: FrameId(3),
                ..
            }
        ));
        assert_eq!(inter.edges[0].link, Link::Node(1));
        let source = &graph.nodes[1];
        assert_eq!(source.poc, 0);
        assert_eq!(
            source.address,
            Address {
                frame: FrameId(3),
                at: (32, 32),
                stage: Stage::Output
            }
        );
        assert_eq!(source.value, inter.edges[0].read.value);
        assert!(graph.nodes.iter().all(|n| n.address.frame != FrameId(4)));
        let detail = project_dependencies(&graph, 0).unwrap();
        assert_eq!(detail.groups[0].title, "L0[1] → #3");
        assert!(detail.groups[0].detail.contains("4480 / 64 = 70"));
        assert_eq!(detail.groups[0].rows[0].target, Some(1));
        assert!(
            project_dependencies(&graph, 1)
                .unwrap()
                .title
                .starts_with("#3 · POC 0")
        );
        assert!(project_dependencies(&graph, graph.nodes.len()).is_none());
        assert!(matches!(source.operations[0].kind, InputKind::Intra { .. }));
        assert_eq!(graph.nodes.len(), 10);
        assert!(
            graph.nodes[2..]
                .iter()
                .all(|n| n.address.stage == Stage::PreFilter)
        );
        assert!(
            source.operations[0]
                .edges
                .iter()
                .any(|e| e.link == Link::ProbeLimit)
        );
        for node in &graph.nodes {
            assert!(node.issue.is_none());
            for op in &node.operations {
                for edge in &op.edges {
                    if let Link::Node(i) = edge.link {
                        assert_eq!(node.source(op, edge.read).0, graph.nodes[i].address);
                        assert_eq!(edge.read.value, graph.nodes[i].value);
                    }
                }
            }
        }
    }

    #[test]
    fn an_individual_input_beyond_the_scan_budget_preserves_only_its_path() {
        let (session, trace) = fixture(5, (32, 32));
        let limits = Limits {
            depth: 3,
            ..Limits::default()
        };
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Y,
            limits,
            || false,
        )
        .unwrap();
        let prior = graph.json().unwrap();
        let edges = &graph.nodes[1].operations[0].edges;
        let last = edges.last().unwrap();
        assert_eq!(last.link, Link::ProbeLimit);
        let report = project_dependencies(&graph, 1).unwrap();
        let chosen = report.groups[0].rows.last().unwrap().follow.unwrap();
        assert!(
            trace_input(
                analyzer_decode::playback(),
                &session,
                &graph,
                chosen,
                || true
            )
            .is_err()
        );
        let focused = trace_input(
            analyzer_decode::playback(),
            &session,
            &graph,
            chosen,
            || false,
        )
        .unwrap();
        assert!(focused.focused);
        assert_eq!(focused.nodes.len(), 3);
        assert_eq!(focused.nodes[2].value, last.read.value);
        assert_eq!(focused.nodes[2].address.at, last.read.at);
        let retained = &focused.nodes[1].operations[0].edges;
        assert_eq!(retained[chosen.edge].link, Link::Node(2));
        assert_eq!(retained[0].link, Link::Deferred);
        let more = project_dependencies(&focused, 2).unwrap();
        let third = more.groups[0].rows[0].follow.unwrap();
        let deep = trace_input(
            analyzer_decode::playback(),
            &session,
            &focused,
            third,
            || false,
        )
        .unwrap();
        assert_eq!(deep.nodes.len(), 4);
        assert_eq!(deep.nodes[3].depth, 3);
        assert!(
            project_dependencies(&deep, 3)
                .unwrap()
                .groups
                .iter()
                .flat_map(|g| &g.rows)
                .all(|r| r.follow.is_none())
        );
        assert!(deep.json().unwrap().len() <= limits.bytes);
        assert_eq!(graph.json().unwrap(), prior);
        let other = fixture(5, (32, 32)).0;
        assert!(
            trace_input(analyzer_decode::playback(), &other, &graph, chosen, || {
                false
            })
            .is_err()
        );
        assert!(
            trace_input(
                analyzer_decode::playback(),
                &session,
                &graph,
                InputIndex {
                    edge: edges.len(),
                    ..chosen
                },
                || false
            )
            .is_err()
        );
    }

    #[test]
    fn a_path_from_a_region_sample_keeps_the_lock_and_remaps_root_indices() {
        let (session, trace) = fixture(4, (32, 32));
        let limits = Limits {
            side: 2,
            ..Limits::default()
        };
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Y,
            limits,
            || false,
        )
        .unwrap();
        let chosen = InputIndex {
            node: 3,
            operation: 0,
            edge: 0,
        };
        let path = trace_input(
            analyzer_decode::playback(),
            &session,
            &graph,
            chosen,
            || false,
        )
        .unwrap();
        assert_eq!(path.nodes[0].address, graph.nodes[0].address);
        assert_eq!(path.roots[0].link, Link::Node(0));
        assert_eq!(path.roots[1].link, Link::Deferred);
        assert_eq!(path.roots[3].link, Link::Node(1));
        assert_eq!(path.nodes[1].address, graph.nodes[3].address);
        let read = &path.nodes[1].operations[0].edges[0];
        assert_eq!(read.link, Link::Node(2));
        assert_eq!(path.nodes[2].address.at, read.read.at);
        assert_eq!(path.nodes[2].value, read.read.value);
        assert!(project_dependencies(&path, 2).unwrap().notices.is_empty());
    }

    #[test]
    fn avc_b_slices_expand_both_lists_and_leave_zero_weight_chroma_reads_unlinked() {
        let bytes = include_bytes!("../../decode/tests/tmvp.h264");
        let input = ByteSource::from_bytes("tmvp.h264", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(input, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let id = session.frames.last().unwrap().id;
        let state = analyzer_decode::playback()
            .video()
            .decode_frame(&session, id);
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, state.frame().unwrap(), (32, 32), || false)
            .unwrap();
        let limits = Limits {
            depth: 1,
            ..Limits::default()
        };
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Cb,
            limits,
            || false,
        )
        .unwrap();
        assert_eq!(graph.nodes.len(), 3);
        let report = project_dependencies(&graph, 0).unwrap();
        assert_eq!(report.summary, "Samples: 3 · 1 layer");
        assert!(report.notices.is_empty());
        let slice = &session.picture_references(id).unwrap().slices[0];
        for (list, at) in [(0, (14, 15)), (1, (18, 17))] {
            let source = &graph.nodes[list + 1];
            assert_eq!(source.address.at, at);
            assert_eq!(Some(source.address.frame), slice.lists[list][0]);
            let group = &report.groups[list];
            assert!(group.detail.contains("Implicit weight 32 / 64"));
            assert_eq!(group.rows[0].target, Some(list + 1));
            assert!(
                group.rows[1..]
                    .iter()
                    .all(|row| row.target.is_none() && row.status == "Not used")
            );
        }
    }

    #[test]
    fn batch_bi_prediction_by_first_frame_use_without_losing_edges() {
        let bytes = include_bytes!("../../decode/tests/tmvp.h264");
        let source = ByteSource::from_bytes("tmvp.h264", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B)
                .unwrap();
        let id = session.frames.last().unwrap().id;
        let state = analyzer_decode::playback()
            .video()
            .decode_frame(&session, id);
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, state.frame().unwrap(), (32, 32), || false)
            .unwrap();
        let limits = Limits {
            side: 2,
            depth: 1,
            ..Limits::default()
        };
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Cb,
            limits,
            || false,
        )
        .unwrap();
        let groups: Vec<_> = graph.nodes[4..]
            .chunk_by(|a, b| a.address.frame == b.address.frame)
            .map(|group| (group[0].address.frame, group.len()))
            .collect();
        let lists = &session.picture_references(id).unwrap().slices[0].lists;
        assert_eq!(
            groups,
            [(lists[0][0].unwrap(), 4), (lists[1][0].unwrap(), 4)]
        );
        for root in &graph.nodes[..4] {
            for op in &root.operations {
                for edge in &op.edges {
                    if let Link::Node(i) = edge.link {
                        assert_eq!(graph.nodes[i].address, root.source(op, edge.read).0);
                        assert_eq!(graph.nodes[i].value, edge.read.value);
                    }
                }
            }
        }
    }

    #[test]
    fn bad_edges_cannot_poison_a_later_read_of_the_same_address() {
        let (session, trace) = fixture(5, (32, 32));
        let graph =
            DependencyGraph::start(&session, &trace, Component::Y, Limits::default()).unwrap();
        let root = &graph.nodes[0];
        let op = &root.operations[0];
        let read = op.edges[0].read;
        let (target, geometry) = root.source(op, read);
        let mut job = Traversal::new(analyzer_decode::playback(), &session, graph, || false);
        let mut bad = geometry;
        bad.crop.width = 0;
        assert_eq!(
            job.resolve(target, bad, 1, Some(read.value)).unwrap(),
            Link::OutsideCrop
        );
        bad.crop.width = geometry.crop.width - 1;
        assert_eq!(
            job.resolve(target, bad, 1, Some(read.value)).unwrap(),
            Link::InputMismatch
        );
        assert_eq!(
            job.resolve(target, geometry, 1, Some(read.value ^ 1))
                .unwrap(),
            Link::InputMismatch
        );
        assert!(!job.probes.visited.contains_key(&target));
        assert_eq!(
            job.resolve(target, geometry, 1, Some(read.value)).unwrap(),
            Link::Node(1)
        );
        assert_eq!(
            job.resolve(target, geometry, 1, Some(read.value ^ 1))
                .unwrap(),
            Link::InputMismatch
        );
        assert_eq!(job.probes.visited[&target], Link::Node(1));
    }

    #[test]
    fn focused_reads_reserve_a_probe_and_only_publish_exportable_links() {
        let (session, trace) = fixture(5, (32, 32));
        let input = InputIndex {
            node: 0,
            operation: 0,
            edge: 0,
        };
        let limits = Limits {
            probes: 1,
            ..Limits::default()
        };
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Y,
            limits,
            || false,
        )
        .unwrap();
        let focused = trace_input(analyzer_decode::playback(), &session, &graph, input, || {
            false
        })
        .unwrap();
        assert_eq!(focused.nodes.len(), 2);
        assert_eq!(focused.limits.probes, 2);
        assert_eq!(graph.limits.probes, 1);
        let second = InputIndex { node: 1, ..input };
        let deeper = trace_input(
            analyzer_decode::playback(),
            &session,
            &focused,
            second,
            || false,
        )
        .unwrap();
        assert_eq!(deeper.nodes.len(), 3);
        assert_eq!(deeper.limits.probes, 3);
        let mut branch = graph.branch(input).unwrap();
        branch.source_name.push_str("-tight-budget");
        branch.limits.bytes = 9999;
        let size = branch.json().unwrap().len();
        assert!((1024..9900).contains(&size));
        for (extra, expected) in [
            (0, Link::Deferred),
            (1, Link::Deferred),
            (2, Link::ByteLimit),
            (10, Link::ByteLimit),
        ] {
            branch.limits.bytes = size + extra;
            let result = trace_input(
                analyzer_decode::playback(),
                &session,
                &branch,
                input,
                || false,
            )
            .unwrap();
            assert_eq!(result.nodes.len(), 1);
            assert_eq!(result.nodes[0].operations[0].edges[0].link, expected);
            assert!(result.json().unwrap().len() <= size + extra);
        }
    }

    #[test]
    fn padding_mismatches_and_unverified_reads_do_not_create_false_links() {
        let (session, mut trace) = fixture(4, (32, 32));
        let limits = Limits {
            depth: 2,
            ..Limits::default()
        };
        let check = |trace: &PredictionTrace, reason| {
            let g = trace_dependencies(
                analyzer_decode::playback(),
                &session,
                trace,
                Component::Y,
                limits,
                || false,
            )
            .unwrap();
            assert_eq!(g.nodes.len(), 1);
            assert_eq!(g.nodes[0].operations[0].edges[0].link, reason);
            assert!(
                project_dependencies(&g, 0).unwrap().groups[0].rows[0]
                    .target
                    .is_none()
            );
        };
        let mut bad = trace.clone();
        let root = &mut trace.inputs.planes[0].groups[0];
        let InputKind::Inter { geometry, .. } = &mut root.kind else {
            unreachable!()
        };
        geometry.crop.x = 30;
        geometry.crop.width -= 30;
        check(&trace, Link::OutsideCrop);
        bad.inputs.planes[0].groups[0].reads[0].value ^= 1;
        check(&bad, Link::InputMismatch);
        bad.inputs.planes[0].issue = Some("Unverified prediction");
        check(&bad, Link::Unverified);
        let unaffected = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &bad,
            Component::Cr,
            limits,
            || false,
        )
        .unwrap();
        assert!(matches!(
            unaffected.nodes[0].operations[0].edges[0].link,
            Link::Node(_)
        ));
    }

    #[test]
    fn area_and_edge_extension_do_not_duplicate_reference_probes() {
        let (session, trace) = fixture(4, (0, 0));
        for c in Component::ALL {
            let limits = Limits {
                side: 2,
                depth: 1,
                ..Limits::default()
            };
            let graph = trace_dependencies(
                analyzer_decode::playback(),
                &session,
                &trace,
                c,
                limits,
                || false,
            )
            .unwrap();
            assert_eq!(graph.roots.len(), 4);
            assert_eq!(graph.nodes.len(), 5);
            for root in &graph.nodes[..4] {
                let input = &root.operations[0].edges[0];
                assert_eq!(input.link, Link::Node(4));
                assert!(input.read.extended_from.is_some());
            }
            assert_eq!(graph.nodes[4].address.at, (0, 0));
            assert_eq!(graph.nodes[4].address.frame, FrameId(3));
            assert!(graph.nodes[4].operations[0].edges.is_empty());
        }
    }

    #[test]
    fn locked_sample_and_export_retain_the_exact_budget_failure() {
        use yams_diagnostics::{DiagnosticReport, find_source};
        let (session, trace) = fixture(4, (32, 32));
        let mut graph =
            DependencyGraph::start(&session, &trace, Component::Y, Limits::default()).unwrap();
        let missing = InputIndex {
            node: 1,
            operation: 0,
            edge: 0,
        };
        assert!(
            matches!(trace_input(analyzer_decode::playback(),&session, &graph, missing, || false),
            Err(DependencyError::InvalidInput(input)) if input == missing)
        );
        graph.limits.bytes = 1024;
        let failure =
            DependencyGraph::start(&session, &trace, Component::Y, graph.limits).unwrap_err();
        let DependencyError::ByteLimit { bytes, limit } = failure else {
            panic!("{failure:?}")
        };
        assert!(bytes > limit);
        assert_eq!(limit, graph.limits.bytes);
        assert!(!graph.fits_budget().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PRIVATE_GRAPH.json");
        let error = crate::Export::Dependencies(Arc::new(graph))
            .write(&session, &path, &[])
            .unwrap_err();
        assert!(matches!(error, analyzer_core::AnalyzerError::Dependency(_)));
        assert!(matches!(find_source::<DependencyError>(&error),
            Some(DependencyError::ByteLimit {bytes: actual, limit: budget}) if *actual == bytes && *budget == limit));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "dependency.byte_limit");
        let text = report.to_string();
        assert!(
            text.contains("limit=1024") && text.contains(&format!("bytes={bytes}")),
            "{text}"
        );
        assert!(!error.public_message().contains("PRIVATE_GRAPH"));
        assert!(!path.exists());
    }

    #[test]
    fn byte_and_depth_limits_leave_an_exportable_frontier() {
        let (session, trace) = fixture(4, (32, 32));
        let direct = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Y,
            Limits::default(),
            || false,
        )
        .unwrap();
        assert_eq!(
            direct.nodes[0].operations[0].edges[0].link,
            Link::DepthLimit
        );
        let limits = Limits {
            depth: 1,
            bytes: direct.json().unwrap().len().max(1024) + 64,
            ..Limits::default()
        };
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Y,
            limits,
            || false,
        )
        .unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].operations[0].edges[0].link, Link::ByteLimit);
        let bytes = graph.json().unwrap();
        assert!(bytes.len() <= limits.bytes);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.json");
        let export = crate::Export::Dependencies(Arc::new(graph));
        export.write(&session, &path, &[]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let json = std::str::from_utf8(&bytes).unwrap();
        for key in [
            "source_id",
            "revision",
            "component",
            "region",
            "input_stage",
            "slice_bytes",
            "poc",
            "interpolated",
            "byte_limit",
        ] {
            assert!(json.contains(key), "{key}");
        }
        assert!(
            export
                .write(&session, &path, std::slice::from_ref(&path))
                .is_err()
        );
        let other = fixture(4, (32, 32)).0;
        let failure = export.write(&other, &path, &[]).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<DependencyError>(&failure),
            Some(DependencyError::RevisionMismatch)
        ));
        assert!(matches!(
            trace_dependencies(
                analyzer_decode::playback(),
                &other,
                &trace,
                Component::Y,
                limits,
                || false
            ),
            Err(DependencyError::RevisionMismatch)
        ));
    }

    #[test]
    fn partial_region_reports_both_limits_and_failures_without_offering_unverified_reads() {
        let (session, trace) = fixture(5, (32, 32));
        let limits = Limits {
            side: 2,
            ..Limits::default()
        };
        let mut graph = DependencyGraph::start(&session, &trace, Component::Y, limits).unwrap();
        graph.roots[1].link = Link::DecodeFailed;
        let report = project_dependencies(&graph, 0).unwrap();
        assert!(
            report
                .notices
                .iter()
                .any(|s| s.starts_with("Decode failed"))
        );
        assert!(report.notices.iter().any(|s| s == "Sample limit reached"));
        graph.nodes[0].issue = Some("Unverified");
        assert!(
            project_dependencies(&graph, 0).unwrap().groups[0]
                .rows
                .iter()
                .all(|row| row.follow.is_none())
        );
    }

    #[test]
    fn partial_regions_invalid_bounds_and_cancelled_traversals_are_explicit() {
        let (session, trace) = fixture(5, (63, 63));
        let limits = Limits {
            side: 4,
            depth: 1,
            probes: 2,
            ..Limits::default()
        };
        let graph = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Cb,
            limits,
            || false,
        )
        .unwrap();
        assert_eq!(graph.roots.len(), 16);
        assert_eq!((graph.region.x, graph.region.y), (28, 28));
        assert_eq!(graph.roots[0].at, (31, 31));
        assert!(graph.roots[2..].iter().all(|p| p.link == Link::ProbeLimit));
        let polls = Cell::new(0);
        let result = trace_dependencies(
            analyzer_decode::playback(),
            &session,
            &trace,
            Component::Y,
            limits,
            || {
                polls.set(polls.get() + 1);
                polls.get() >= 3
            },
        );
        assert!(matches!(result, Err(DependencyError::Cancelled)));
        for cfg in [
            Limits { side: 0, ..limits },
            Limits { depth: 5, ..limits },
            Limits { bytes: 0, ..limits },
            Limits {
                probes: 0,
                ..limits
            },
        ] {
            assert!(matches!(
                trace_dependencies(analyzer_decode::playback(),&session, &trace, Component::Y, cfg, || false),
                Err(DependencyError::InvalidLimits(actual)) if actual == cfg
            ));
        }
    }
}
