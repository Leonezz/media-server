//! Install independent timelines, including reference lists only for
//! algorithms that actually produce them.
mod fields;

use super::{parameters, references};
use crate::ingest::presentation::{Algorithm, InBandConfiguration, Producers, RecordProducer};
use analyzer_core::{
    AnalyzerResult, FrameId, Key, RecordContext, ReferenceLists, TrackId, VideoAnalyzer,
    ViewDescriptor, ViewKind,
    presentation::{PresentationIndex, Restart},
};
use imbl::HashMap;

/// The track summary covers every configuration observed so far. Only a
/// restriction derived from selected parameters may be refined per picture.
pub fn record_preview_compatible(
    session: &crate::AnalysisSession,
    frame: &crate::MediaFrame,
) -> bool {
    use crate::{DecoderParameters, index::BuiltinSession};
    let Some(caps) = session.track_capabilities(frame.track_id) else {
        return true;
    };
    if frame.codec == crate::codecs::HEVC
        && caps.indexed
        && caps.demux_supported
        && let Some(summary) = session
            .builtin()
            .and_then(|s| s.video(crate::codecs::HEVC_ID))
            .and_then(|v| v.hevc.get(&frame.track_id))
        && summary == &caps.reason
        && let Some(selected) = session.hevc_decoder_parameters(frame.id)
    {
        return selected.supports_reconstruction;
    }
    caps.preview_compatible
}

#[derive(Debug, Clone, Default)]
pub(crate) struct NalVideo {
    configs: Producers<NalConfig>,
    lists: Lists,
    publications: HashMap<FrameId, InBandConfiguration>,
    hevc: HashMap<TrackId, Option<crate::TrackCapabilityReason>>,
}

#[derive(Debug, Clone, Default)]
struct NalConfig;
impl Algorithm for NalConfig {
    fn process(_: &mut RecordProducer<'_, Self>, _: RecordContext<'_>) -> AnalyzerResult<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
struct Lists {
    rtp: Option<parameters::rtp::RtpRecords>,
    parameters: HashMap<TrackId, parameters::ParameterTimeline>,
    // A container owns the transitions only for its interpreted tracks.
    // Other tracks keep their own incremental NAL history on every append.
    committed: HashMap<TrackId, parameters::ParameterTimeline>,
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
        let committed = self.committed.get(&frame.track_id);
        let mut projected_units = None;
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
            let Ok(units) = projection else {
                if committed.is_none() {
                    self.parameters
                        .entry(frame.track_id)
                        .or_default()
                        .discontinuity(frame.id);
                }
                self.references
                    .reject(frame, crate::ReferenceError::Damaged { frame: frame.id });
                return None;
            };
            if committed.is_none()
                && let timeline = self.parameters.entry(frame.track_id).or_default()
                && let Err(error) = timeline.observe_projected(record, units)
            {
                timeline.discontinuity(frame.id);
                self.references.reject(frame, error);
                return None;
            }
            if units.iter().any(|unit| unit.unit.is_none()) {
                // A synthetic slice header has no physical unit ID. Keep its
                // parameter history, but never publish a partial slice list.
                if frame.kind != crate::FrameKind::Config {
                    self.references.note_unindexed_record();
                    self.references.interrupt(frame.track_id);
                }
                return None;
            }
            projected_units = Some(units);
        } else if committed.is_none()
            && !self.rtp.as_ref().is_some_and(|r| r.contains(frame.id))
            && !record.description.is_some_and(|d| d.inspection_only)
        {
            // A rejected sample can still expose an intact parameter NAL for
            // inspection. Only the interpreter knows whether it committed.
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
        let parameters = committed.or_else(|| self.parameters.get(&frame.track_id));
        if frame.codec == crate::codecs::AVC
            && (format == crate::formats::MP4 || format == crate::formats::MATROSKA)
            && record.projected.is_none()
        {
            return self
                .fields
                .observe(record, parameters, &mut self.references, graph);
        }
        self.references.observe(
            frame,
            None,
            record.units,
            source,
            projected_units,
            parameters,
        );
        None
    }
}

impl NalVideo {
    pub(super) fn bind_rtp(&mut self, records: parameters::rtp::RtpRecords) {
        self.lists.rtp = Some(records);
    }

    pub(super) fn bind_container(
        &mut self,
        timelines: HashMap<TrackId, parameters::ParameterTimeline>,
        publications: HashMap<FrameId, InBandConfiguration>,
    ) {
        self.lists.committed = timelines;
        self.publications = publications;
    }

    fn timelines(&self) -> impl Iterator<Item = &parameters::ParameterTimeline> {
        self.lists
            .parameters
            .values()
            .chain(self.lists.committed.values())
    }

    pub(super) fn unobserved_parameter_records(&self) -> usize {
        self.timelines()
            .map(|t| t.unobserved.saturating_add(t.awaiting_sources.len()))
            .fold(0, usize::saturating_add)
    }

    pub(super) fn first_unobserved_record(&self) -> Option<FrameId> {
        self.timelines()
            .flat_map(|t| {
                t.first_unobserved
                    .into_iter()
                    .chain(t.awaiting_sources.iter().next().copied())
            })
            .min()
    }

    pub(super) fn first_omitted_change(&self) -> Option<FrameId> {
        self.timelines()
            .filter_map(parameters::ParameterTimeline::first_omitted)
            .min()
    }

    pub(super) fn omitted_parameter_changes(&self) -> usize {
        self.timelines()
            .map(parameters::ParameterTimeline::omitted)
            .fold(0, usize::saturating_add)
    }

    // Keep one result per resolved track. Missing entries still use the
    // declaration, e.g. damaged pictures without a usable slice header.
    fn observe_hevc(&mut self, record: RecordContext<'_>) {
        let frame = record.frame;
        if frame.codec != crate::codecs::HEVC
            || !(record.format == crate::formats::MP4
                || record.format == crate::formats::MATROSKA
                || record.format == crate::formats::HEVC_ANNEX_B)
            || matches!(self.hevc.get(&frame.track_id), Some(Some(_)))
        {
            return;
        }
        let Some(picture) = self.lists.references.picture(frame.id) else {
            return;
        };
        let Some(active) = references::selected_hevc(picture, |id| {
            let first = record.units.get(id.0 as usize)?;
            Some(
                self.parameters(frame.track_id)?
                    .at_frame(first.frame_id, first.byte_range.start)
                    .hevc(),
            )
        }) else {
            return;
        };
        let reason = crate::codecs::hevc_limit(active.base_layer.present(), Some(active.sequence))
            .or_else(|| {
                (!active.supports_reconstruction).then(|| {
                    crate::TrackCapabilityReason::InvalidDecoderConfig {
                        code: "inconsistent_hevc_parameters".into(),
                    }
                })
            });
        if reason.is_some() || !self.hevc.contains_key(&frame.track_id) {
            self.hevc.insert(frame.track_id, reason);
        }
    }

    pub(super) fn parameters(&self, track: TrackId) -> Option<&parameters::ParameterTimeline> {
        self.lists
            .committed
            .get(&track)
            .or_else(|| self.lists.parameters.get(&track))
    }

    pub(super) fn reference_index(&self) -> &references::ReferenceIndex {
        &self.lists.references
    }
}

impl super::SessionIndex {
    pub(crate) fn resolve_video_preview(&self, draft: &mut crate::ingest::IngestDraft) {
        let Some(video) = self.video(crate::codecs::HEVC_ID) else {
            return;
        };
        for (&id, active) in &video.hevc {
            let Some(caps) = crate::ingest::track_capabilities_mut(draft, id) else {
                continue;
            };
            // The selected PPS supersedes the provisional hvcC format,
            // never an invalid configuration or a container restriction.
            if caps.indexed
                && caps.demux_supported
                && crate::codecs::hevc_provisional(caps.reason.as_ref())
            {
                caps.reason.clone_from(active);
                caps.preview_compatible = caps.reason.is_none();
            }
        }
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
        if let Some(records) = &self.lists.rtp
            && records.contains(record.frame.id)
        {
            let track = record.frame.track_id;
            let timeline = self.lists.parameters.entry(track).or_default();
            let boundary = timeline.observe_rtp(record, records);
            if boundary != parameters::rtp::Boundary::Continuous {
                self.lists.references.interrupt(track);
            }
            if boundary == parameters::rtp::Boundary::Reset {
                self.configs.reset_track(track, graph);
            }
        }
        let update = self.publications.get(&record.frame.id);
        self.configs.record_with_update(graph, record, update)?;
        let recovered = self.lists.observe(record, graph);
        self.observe_hevc(record);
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
