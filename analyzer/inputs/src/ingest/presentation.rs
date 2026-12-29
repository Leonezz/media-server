//! Common configuration history. Each installed producer owns only its
//! codec state. A new track starts empty, even on a retained live snapshot.
mod av1;
mod vp;
pub(crate) use av1::Av1;
pub(crate) use vp::{Vp8, Vp9};

use crate::{
    AnalyzerResult, ByteSource, FrameId, FrameKind, MediaFrame, SubUnitId, TrackId,
    index::parameters::{ParameterTimeline, VideoParameters},
    presentation::{
        ActionKind, Configuration, ConfigurationCause, ConfigurationId, DecodeActionId,
        MissingDependency, PresentationIndex, Restart,
    },
};
use analyzer_core::{
    Key, RecordContext, SampleDescription, VideoAnalyzer, ViewDescriptor, ViewKind,
};
use imbl::HashMap;

pub(crate) trait Algorithm:
    Clone + std::fmt::Debug + Default + Send + Sync + 'static
{
    const VIEWS: &'static [ViewDescriptor] = &[];
    fn process(p: &mut RecordProducer<'_, Self>, record: RecordContext<'_>) -> AnalyzerResult<()>;
    fn end(&mut self, _graph: &mut PresentationIndex) {}
    fn reset(&mut self, _graph: &mut PresentationIndex) {}
    fn discard_configuration(&mut self) {}
    fn invalidates_configuration() -> bool {
        false
    }
    fn inline_configuration(_record: RecordContext<'_>) -> bool {
        false
    }
    fn configuration(
        _p: &mut RecordProducer<'_, Self>,
        _id: ConfigurationId,
        _record: RecordContext<'_>,
    ) -> AnalyzerResult<()> {
        Ok(())
    }
    fn pending_start(&self, _graph: &PresentationIndex) -> Option<usize> {
        None
    }
    fn prefix_unchanged(&self, _before: &PresentationIndex, _after: &PresentationIndex) -> bool {
        true
    }
}

/// A bounded sample is one independently decodable display frame.
#[derive(Debug, Clone, Default)]
pub(crate) struct IntraVideo;

impl Algorithm for IntraVideo {
    fn process(p: &mut RecordProducer<'_, Self>, record: RecordContext<'_>) -> AnalyzerResult<()> {
        // Require the whole picture. Metadata and uninspected tails
        // cannot provide the source of a reconstruction.
        if let Some(unit) = record.children().find(|u| {
            matches!(
                u.kind,
                crate::units::PRORES_FRAME | crate::units::JPEG_IMAGE
            ) && u.byte_range == p.frame.payload_range
        }) {
            p.graph
                .reconstruct(p.frame.id, p.frame.track_id, None, unit.id, None, true);
        }
        Ok(())
    }
}

/// One complete H.262 frame, field pair or coded Visual VOP is one reconstruction.
/// Sample timing and suppression stay with the container.
#[derive(Debug, Clone, Default)]
pub(crate) struct MpegVideo {
    inputs: ParameterTimeline,
}

impl Producers<MpegVideo> {
    pub(crate) fn bind_parameters(&mut self, track: TrackId, inputs: ParameterTimeline) {
        self.tracks.entry(track).or_default().algorithm.inputs = inputs;
    }
}

impl Algorithm for MpegVideo {
    fn invalidates_configuration() -> bool {
        true
    }

    fn process(p: &mut RecordProducer<'_, Self>, record: RecordContext<'_>) -> AnalyzerResult<()> {
        if p.frame.kind == FrameKind::Unit {
            // The bounded sample reader retires the active sequence at a
            // header-only record too. A later in-band I starts on its own.
            *p.config = None;
            return Ok(());
        }
        let (kind, configured) = match p.state.inputs.at_frame(p.frame.id, 0) {
            VideoParameters::H262(input) => {
                (crate::units::MPEG2_HEADERS, input.configuration().is_some())
            }
            VideoParameters::Vop(input) => (
                crate::units::MPEG4_HEADERS,
                input.timeline().configuration().is_some(),
            ),
            _ => return Ok(()),
        };
        if matches!(p.frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
            && let Some(unit) = record
                .children()
                .find(|u| u.kind == kind && u.byte_range == p.frame.payload_range)
        {
            // A sequence end on the preceding picture retires the file
            // configuration without producing a separate container record.
            if p.config.is_some() && !configured {
                *p.config = None;
                p.graph.set_sample_configuration(p.frame.id, None);
            }
            let active = p
                .graph
                .sample_for_record(p.frame.id)
                .and_then(|s| s.configuration);
            p.graph
                .reconstruct(p.frame.id, p.frame.track_id, active, unit.id, None, true);
        }
        Ok(())
    }
}

impl Algorithm for () {
    fn process(_: &mut RecordProducer<'_, Self>, _: RecordContext<'_>) -> AnalyzerResult<()> {
        Ok(())
    }
}

/// A committed generation. Continuity is independent of how much source
/// detail the evidence budget could retain.
#[derive(Clone, Debug)]
pub(crate) struct InBandConfiguration {
    pub reset: bool,
    pub units: std::sync::Arc<[SubUnitId]>,
}

#[derive(Debug, Clone, Default)]
struct TrackState<A> {
    epoch: Option<u64>,
    config: Option<ConfigurationId>,
    pending_configuration: bool,
    algorithm: A,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Producers<A = ()> {
    tracks: HashMap<TrackId, TrackState<A>>,
}

impl<A: Algorithm> VideoAnalyzer for Producers<A> {
    fn views(&self) -> &'static [ViewDescriptor] {
        A::VIEWS
    }
    fn finish(&mut self, graph: &mut PresentationIndex) {
        for (_, state) in self.tracks.iter_mut() {
            state.algorithm.end(graph);
        }
    }
    fn pending_start(&self, graph: &PresentationIndex) -> Option<usize> {
        self.tracks
            .values()
            .filter_map(|s| s.algorithm.pending_start(graph))
            .min()
    }
    fn prefix_unchanged(&self, before: &PresentationIndex, after: &PresentationIndex) -> bool {
        self.tracks
            .values()
            .all(|s| s.algorithm.prefix_unchanged(before, after))
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<Option<FrameId>> {
        self.record(graph, record)
    }
}
impl<A: Algorithm> Producers<A> {
    pub(crate) fn record(
        &mut self,
        graph: &mut PresentationIndex,
        record: RecordContext<'_>,
    ) -> AnalyzerResult<Option<FrameId>> {
        self.record_with_update(graph, record, None)
    }

    pub(crate) fn record_with_update(
        &mut self,
        graph: &mut PresentationIndex,
        record: RecordContext<'_>,
        update: Option<&InBandConfiguration>,
    ) -> AnalyzerResult<Option<FrameId>> {
        let RecordContext {
            source,
            frame,
            description: metadata,
            epoch,
            sample: is_sample,
            ..
        } = record;
        let state = self.tracks.entry(frame.track_id).or_default();
        if state.epoch != epoch {
            state.algorithm.reset(graph);
            state.pending_configuration = false;
        }
        state.epoch = epoch;
        // A new description can arrive together with its first in-band
        // replacement. No previous generation owns this sample at entry.
        if update.is_some_and(|u| u.reset) {
            state.config = None;
        }
        if is_sample {
            let active = state
                .config
                .filter(|_| metadata.is_none_or(|m| m.has_configuration));
            graph.set_sample_configuration(frame.id, active);
        }
        let mut producer = RecordProducer {
            state: &mut state.algorithm,
            config: &mut state.config,
            graph,
            frame,
            metadata,
            source,
            completed_key: None,
        };
        if frame.is_corrupted {
            producer.damage(frame.sub_units.clone());
            state.pending_configuration = false;
            if frame.kind == FrameKind::Config || A::invalidates_configuration() {
                producer.state.discard_configuration();
                *producer.config = None;
            }
            return Ok(None);
        }
        if frame.kind == FrameKind::Config && !A::inline_configuration(record) {
            if metadata.is_some_and(|r| r.in_band) {
                state.pending_configuration = true;
                return Ok(None);
            }
            state.pending_configuration = false;
            producer.state.reset(producer.graph);
            producer.state.discard_configuration();
            let cause = if metadata.is_some() {
                ConfigurationCause::Description
            } else {
                ConfigurationCause::SequenceHeader
            };
            // Config children may overlap their owning record. Publish the
            // original record once, never its mounts as extra source bytes.
            let origins = configuration_origins(record);
            let id = producer.configure(cause, origins);
            A::configuration(&mut producer, id, record)?;
            return Ok(None);
        }
        if std::mem::take(&mut state.pending_configuration) {
            // Only the committing interpreter knows which NALs contributed.
            // A missing source is preferable to guessing from this sample.
            let origins = update.map_or_else(Vec::new, |u| u.units.to_vec());
            producer.configure(ConfigurationCause::InBand, origins);
        }
        if frame.kind == FrameKind::Unit && metadata.is_some_and(|m| !m.supported) {
            producer.state.reset(producer.graph);
            return Ok(None);
        }
        A::process(&mut producer, record)?;
        if is_sample {
            producer.state.end(producer.graph);
        }
        Ok(producer.completed_key)
    }
}

fn configuration_origins(record: RecordContext<'_>) -> Vec<SubUnitId> {
    let mut end = None;
    record
        .children()
        .filter(|u| {
            u.byte_range.start >= record.frame.payload_range.start
                && u.byte_range.end <= record.frame.payload_range.end
        })
        .filter_map(|u| {
            if end.is_some_and(|limit| u.byte_range.end <= limit) {
                return None;
            }
            end = Some(u.byte_range.end);
            Some(u.id)
        })
        .collect()
}

pub(crate) struct RecordProducer<'a, A> {
    state: &'a mut A,
    config: &'a mut Option<ConfigurationId>,
    graph: &'a mut PresentationIndex,
    frame: &'a MediaFrame,
    metadata: Option<SampleDescription>,
    source: &'a ByteSource,
    completed_key: Option<FrameId>,
}
impl<A: Algorithm> RecordProducer<'_, A> {
    fn push(&mut self, kind: ActionKind, units: Vec<SubUnitId>) -> DecodeActionId {
        self.graph.push(
            self.frame.id,
            self.frame.track_id,
            *self.config,
            kind,
            units,
        )
    }

    fn damage(&mut self, units: Vec<SubUnitId>) {
        self.state.reset(self.graph);
        self.graph.set_restart(self.frame.id, Restart::Damaged);
        self.push(
            ActionKind::Unresolved(MissingDependency::DamagedInput),
            units,
        );
    }

    fn configure(&mut self, cause: ConfigurationCause, units: Vec<SubUnitId>) -> ConfigurationId {
        let previous = *self.config;
        let generation = match self.metadata {
            Some(m) if cause != ConfigurationCause::SequenceHeader => m.generation,
            _ => previous
                .and_then(|id| self.graph.configuration(id))
                .map_or(0, |p| p.generation + 1),
        };
        let id = self.graph.configure(|id| Configuration {
            id,
            track: self.frame.track_id,
            record: self.frame.id,
            cause,
            description: self.metadata.map(|m| m.index),
            generation,
            previous: if cause == ConfigurationCause::InBand {
                previous
            } else {
                None
            },
            units: units.clone(),
        });
        *self.config = Some(id);
        self.push(ActionKind::Configure(id), units);
        id
    }
}
