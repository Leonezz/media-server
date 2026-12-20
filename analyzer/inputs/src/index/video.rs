//! Install independent timelines, including reference lists only for
//! algorithms that actually produce them.
use super::{parameters, references};
use crate::ingest::presentation::{Producers, RecordProducer, configuration_only};
use analyzer_core::{
    AnalyzerResult, FrameId, Key, RecordContext, ReferenceLists, SubUnit, TrackId, VideoAnalyzer,
    ViewDescriptor, ViewKind, presentation::PresentationIndex,
};
use imbl::HashMap;

#[derive(Debug, Clone)]
pub(crate) struct Video {
    pub(crate) producers: Producers,
    consume: fn(&mut RecordProducer<'_>, &SubUnit) -> AnalyzerResult<()>,
    views: &'static [ViewDescriptor],
    lists: Option<Lists>,
}

#[derive(Debug, Clone, Default)]
struct Lists {
    parameters: HashMap<TrackId, parameters::ParameterTimeline>,
    references: references::ReferenceIndex,
}
impl Lists {
    fn observe(&mut self, record: RecordContext<'_>) {
        let RecordContext {
            format,
            source,
            frame,
            ..
        } = record;
        for unit in frame
            .sub_units
            .iter()
            .filter_map(|id| record.units.get(id.0 as usize))
        {
            if parameters::is_parameter_unit(&unit.kind) {
                self.parameters
                    .entry(frame.track_id)
                    .or_default()
                    .observe(format, source, unit);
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
        if !matches!(format, crate::formats::PCAP | crate::formats::PCAP_NG) {
            self.references.observe(
                frame,
                record.units,
                source,
                self.parameters.get(&frame.track_id),
            );
        }
    }
}

impl Video {
    pub(super) fn temporal(
        consume: fn(&mut RecordProducer<'_>, &SubUnit) -> AnalyzerResult<()>,
        views: &'static [ViewDescriptor],
    ) -> Self {
        Self {
            producers: Producers::default(),
            consume,
            views,
            lists: None,
        }
    }
    pub(super) fn with_lists() -> Self {
        Self {
            lists: Some(Lists::default()),
            ..Self::temporal(
                configuration_only,
                const {
                    &[ViewDescriptor {
                        key: Key::literal("reference-lists"),
                        title: "Reference lists",
                        kind: ViewKind::References,
                    }]
                },
            )
        }
    }
    pub(super) fn parameters(&self, track: TrackId) -> Option<&parameters::ParameterTimeline> {
        self.lists.as_ref()?.parameters.get(&track)
    }
}
impl VideoAnalyzer for Video {
    fn views(&self) -> &'static [ViewDescriptor] {
        self.views
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<Option<FrameId>> {
        let recovered = self.producers.observe(graph, record, self.consume)?;
        if let Some(lists) = &mut self.lists {
            lists.observe(record);
        }
        Ok(recovered)
    }
    fn references(&self) -> Option<&dyn ReferenceLists> {
        Some(&self.lists.as_ref()?.references)
    }
    fn finish(&mut self, g: &mut PresentationIndex) {
        self.producers.finish(g)
    }
    fn pending_start(&self, g: &PresentationIndex) -> Option<usize> {
        self.producers.pending_start(g)
    }
    fn prefix_unchanged(&self, before: &PresentationIndex, after: &PresentationIndex) -> bool {
        self.producers.prefix_unchanged(before, after)
    }
}
