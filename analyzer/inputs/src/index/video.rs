//! Install independent timelines, including reference lists only for
//! algorithms that actually produce them.
use super::{parameters, references};
use crate::ingest::presentation::Producers;
use analyzer_core::{
    AnalyzerResult, FrameId, Key, RecordContext, ReferenceLists, TrackId, VideoAnalyzer,
    ViewDescriptor, ViewKind, presentation::PresentationIndex,
};
use imbl::HashMap;

#[derive(Debug, Clone, Default)]
pub(crate) struct NalVideo {
    configs: Producers,
    lists: Lists,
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
        self.lists.observe(record);
        Ok(None)
    }
    fn references(&self) -> Option<&dyn ReferenceLists> {
        Some(&self.lists.references)
    }
}
