//! Install independent timelines, including reference lists only for
//! algorithms that actually produce them.
mod fields;

use super::{parameters, references};
use crate::ingest::presentation::{Algorithm, Producers, RecordProducer};
use analyzer_core::{
    AnalyzerResult, FrameId, Key, RecordContext, ReferenceLists, TrackId, VideoAnalyzer,
    ViewDescriptor, ViewKind,
    presentation::{PresentationIndex, Restart},
};
use imbl::HashMap;

#[derive(Debug, Clone, Default)]
pub(crate) struct NalVideo {
    configs: Producers<NalConfig>,
    lists: Lists,
}

#[derive(Debug, Clone, Default)]
struct NalConfig;
impl Algorithm for NalConfig {
    fn in_band_parameter(kind: &crate::SubUnitKind) -> bool {
        parameters::is_parameter_unit(kind)
    }
    fn process(_: &mut RecordProducer<'_, Self>, _: RecordContext<'_>) -> AnalyzerResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
struct Lists {
    parameters: HashMap<TrackId, parameters::ParameterTimeline>,
    references: references::ReferenceIndex,
    fields: fields::Fields,
    epochs: HashMap<TrackId, u64>,
}
impl Lists {
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> Option<FrameId> {
        let RecordContext {
            format,
            source,
            frame,
            ..
        } = record;
        if let Some(projection) = record.projected {
            if let Some(epoch) = record.epoch
                && self
                    .epochs
                    .insert(frame.track_id, epoch)
                    .is_some_and(|last| last != epoch)
            {
                self.references.interrupt(frame.track_id);
                if let Some(timeline) = self.parameters.get_mut(&frame.track_id) {
                    timeline.discontinuity(frame.id);
                }
            }
            let timeline = self.parameters.entry(frame.track_id).or_default();
            let Ok(units) = projection else {
                timeline.discontinuity(frame.id);
                self.references
                    .reject(frame, crate::ReferenceError::Damaged { frame: frame.id });
                return None;
            };
            if let Err(error) = timeline.observe_projected(record, units) {
                timeline.discontinuity(frame.id);
                self.references.reject(frame, error);
                return None;
            }
            if units.iter().any(|unit| unit.unit.is_none()) {
                // A synthetic slice header has no physical unit ID. Keep its
                // parameter history, but never publish a partial slice list.
                if frame.kind != crate::FrameKind::Config {
                    self.references.interrupt(frame.track_id);
                }
                return None;
            }
        } else {
            for unit in record.children() {
                if parameters::is_parameter_unit(&unit.kind) {
                    self.parameters.entry(frame.track_id).or_default().observe(
                        format.profile.configuration_update,
                        source,
                        unit,
                    );
                    // The record already includes the SPS/PPS sub-units exposed
                    // for navigation. Do not apply them a second time.
                    if matches!(
                        unit.kind,
                        crate::units::AVC_DECODER_CONFIG | crate::units::HEVC_DECODER_CONFIG
                    ) {
                        break;
                    }
                }
            }
        }
        let parameters = self.parameters.get(&frame.track_id);
        if frame.codec == crate::codecs::AVC
            && (format == crate::formats::MP4 || format == crate::formats::MATROSKA)
            && record.projected.is_none()
        {
            return self
                .fields
                .observe(record, parameters, &mut self.references, graph);
        }
        self.references
            .observe(frame, None, record.units, record.source, parameters);
        None
    }
}

impl NalVideo {
    pub(super) fn parameters(&self, track: TrackId) -> Option<&parameters::ParameterTimeline> {
        self.lists.parameters.get(&track)
    }
}
impl VideoAnalyzer for NalVideo {
    fn views(&self) -> &'static [ViewDescriptor] {
        const {
            &[ViewDescriptor {
                key: Key::literal("reference-lists"),
                title: "Reference lists",
                kind: ViewKind::References,
            }]
        }
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<Option<FrameId>> {
        self.configs.record(graph, record)?;
        let recovered = self.lists.observe(record, graph);
        // A container key flag remains visible on the source record. An
        // active reference to an earlier picture rules out a cold restart.
        let id = record.frame.id;
        if graph.restart(id) == Restart::Candidate
            && self
                .lists
                .references
                .picture(id)
                .is_some_and(|picture| picture.slots().flatten().any(|&source| source < id))
        {
            graph.set_restart(id, Restart::Dependent);
        }
        Ok(recovered)
    }
    fn pending_start(&self, _: &PresentationIndex) -> Option<usize> {
        self.lists.fields.pending_start()
    }
    fn prefix_unchanged(&self, before: &PresentationIndex, after: &PresentationIndex) -> bool {
        self.lists.fields.prefix_unchanged(before, after)
    }
    fn finish(&mut self, graph: &mut PresentationIndex) {
        self.lists.fields.finish(&mut self.lists.references, graph)
    }
    fn references(&self) -> Option<&dyn ReferenceLists> {
        Some(&self.lists.references)
    }
}
