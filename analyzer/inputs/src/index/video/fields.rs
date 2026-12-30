//! A container may store the two coded fields in separate access units.
//! Keep both records and attach their slices to one presentation action.
//! Never join byte ranges, move packets or publish an incomplete DPB entry.
use std::sync::Arc;

use analyzer_core::{
    FrameId, FrameKind, MediaFrame, RecordContext, ReferenceError, SubUnitId, SubUnitKind, TrackId,
    presentation::{
        ActionKind, ConfigurationCause, DecodeActionId, MissingDependency, PresentationIndex,
        Restart, Sample,
    },
};
use codec_h264::{nalu_type::NALUType, slice::SliceHeader};
use imbl::HashMap;
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::index::{parameters::ParameterTimeline, references::ReferenceIndex};

#[derive(Debug, thiserror::Error)]
#[error("Missing complementary AVC field")]
struct MissingField;

impl Diagnostic for MissingField {
    fn diagnostic(&self) -> Option<Reason> {
        Some(reason!("references.avc_unpaired_field"))
    }
}

enum Coding {
    Complete,
    Field(Box<Field>),
}

struct Field {
    header: SliceHeader,
    ends_sequence: bool,
    slices: Vec<SubUnitId>,
}

/// An access unit containing exactly one coded field can start or finish
/// a pair. A complete frame or a pair in one sample takes the ordinary path.
fn layout(
    record: RecordContext<'_>,
    parameters: Option<&ParameterTimeline>,
    references: &mut ReferenceIndex,
) -> Option<Coding> {
    let frame = record.frame;
    if !record.sample
        || frame.is_corrupted
        || frame.is_error_propagated
        || !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
        || record.description.is_some_and(|d| !d.supported)
    {
        return None;
    }
    let parameters = parameters?;
    let mut field: Option<Field> = None;
    for unit in record.children() {
        let SubUnitKind::Tagged {
            schema: crate::units::H264_NALU,
            code,
        } = unit.kind
        else {
            continue;
        };
        match NALUType::from_header_byte(code) {
            NALUType::IDRSlice | NALUType::NonIDRSlice => {}
            NALUType::EndOfSequence | NALUType::EndOfStream => {
                field.as_mut()?.ends_sequence = true;
                continue;
            }
            kind if kind.is_vcl() => return None,
            _ => continue,
        }
        let snapshot = parameters.snapshot(unit.frame_id, unit.byte_range.start)?;
        let sets = snapshot.sets.avc();
        if !sets.may_contain_fields() {
            return None;
        }
        // On a read or parse failure the normal reference tracker reports
        // the exact failing unit and invalidates the track's prior state.
        let Ok(bytes) = record.source.slice_bytes(unit.byte_range.clone()) else {
            return None;
        };
        let Ok((header, sps)) = sets.parse_slice(&bytes) else {
            return None;
        };
        if header.field_pic_flag != Some(true) {
            return Some(Coding::Complete);
        }
        // A successfully parsed field remains a local selection even if
        // the complementary field never arrives or the picture later fails.
        references.select_avc(
            unit.id,
            snapshot,
            header.pic_parameter_set_id,
            sps.seq_parameter_set_id,
        );
        if let Some(first) = &mut field {
            if first.ends_sequence {
                return None;
            }
            if !first.header.same_picture(&header) {
                // Includes a complementary pair already in one sample.
                return Some(Coding::Complete);
            }
            first.slices.push(unit.id);
        } else {
            field = Some(Field {
                header,
                ends_sequence: false,
                slices: vec![unit.id],
            });
        }
    }
    field.map(|f| Coding::Field(Box::new(f)))
}

#[derive(Debug)]
struct Pending {
    frame: MediaFrame,
    origin: Option<SubUnitId>,
    header: SliceHeader,
    sample: Sample,
    generation: Option<u64>,
    action: DecodeActionId,
}

impl Pending {
    fn matches(
        &self,
        next: &Field,
        sample: &Sample,
        generation: Option<u64>,
        graph: &PresentationIndex,
    ) -> bool {
        if self.sample.epoch != sample.epoch
            || self.sample.description != sample.description
            || !self.header.complementary_field(&next.header)
        {
            return false;
        }
        // Each field can activate a different PPS. The picture tracker
        // checks sequence compatibility using the SPS at each slice.
        if self.sample.configuration == sample.configuration {
            return self.generation == generation;
        }
        // avc3 can publish a derived configuration just before this field.
        // Require the link back to the first field, not merely the same
        // sample description or a newer generation number. Source units
        // are optional evidence and never a condition for pairing.
        sample
            .configuration
            .and_then(|id| graph.configuration(id))
            .is_some_and(|c| {
                c.cause == ConfigurationCause::InBand
                    && c.record == sample.record
                    && c.previous.is_some()
                    && c.previous == self.sample.configuration
                    && Some(c.generation) == generation
                    && c.generation
                        .checked_sub(1)
                        .is_some_and(|g| Some(g) == self.generation)
            })
    }

    fn complete(
        &self,
        record: RecordContext<'_>,
        units: impl Iterator<Item = SubUnitId>,
        parameters: Option<&ParameterTimeline>,
        references: &mut ReferenceIndex,
        graph: &mut PresentationIndex,
    ) -> Option<FrameId> {
        let first = self.frame.id;
        let second = record.frame.id;
        references.observe(
            &self.frame,
            Some(record.frame),
            record.units,
            record.source,
            None,
            parameters,
        );
        graph.set_restart(second, Restart::Dependent);
        // Only the tracker can verify the complete sequence, marking and
        // reference state. A rejected pair must not claim the second sample.
        if references.picture(first).is_none() {
            graph.reject_pending(self.action, MissingDependency::UnpairedField);
            return None;
        }
        for slice in units {
            graph.extend(self.action, slice);
        }
        graph.no_display(second);
        // A container can suppress presentation while retaining the picture
        // and its two sets of original slice locations.
        let visible = graph.has_display(first) != Some(false);
        graph.complete(self.action, None, true);
        if !visible {
            graph.suppress_output(first);
        }
        if self.frame.kind == FrameKind::VideoKey && self.header.idr_pic_id.is_some() {
            graph.set_restart(first, Restart::Candidate);
            return Some(first);
        }
        graph.set_restart(first, Restart::Dependent);
        None
    }

    fn reject(&self, references: &mut ReferenceIndex, graph: &mut PresentationIndex) {
        graph.reject_pending(self.action, MissingDependency::UnpairedField);
        references.reject(
            &self.frame,
            ReferenceError::at(
                &self.frame,
                "references.avc_field",
                self.origin,
                "Missing complementary AVC field",
                MissingField,
            ),
        );
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Fields(HashMap<TrackId, Arc<Pending>>);

impl Fields {
    pub(super) fn observe(
        &mut self,
        record: RecordContext<'_>,
        parameters: Option<&ParameterTimeline>,
        references: &mut ReferenceIndex,
        graph: &mut PresentationIndex,
    ) -> Option<FrameId> {
        let frame = record.frame;
        let track = frame.track_id;
        // This empty record announces an update derived from the next
        // sample. Its Configure action and actual NALs belong to that sample.
        if frame.kind == FrameKind::Config
            && !record.sample
            && frame.sub_units.is_empty()
            && !frame.is_corrupted
            && !frame.is_error_propagated
            && record.description.is_some_and(|d| d.supported && d.in_band)
        {
            return None;
        }
        let previous = self.0.remove(&track);
        let current =
            layout(record, parameters, references).zip(graph.sample_for_record(frame.id).copied());
        let Some((coding, mut sample)) = current else {
            if let Some(open) = previous {
                open.reject(references, graph);
            }
            references.observe(frame, None, record.units, record.source, None, parameters);
            return None;
        };
        // The physical sample names the configuration at entry. A prior
        // in-band action in this same sample can already have replaced it.
        if let Some(config) = graph
            .actions_for_record(frame.id)
            .rev()
            .find_map(|a| match a.kind {
                ActionKind::Configure(id) => Some(id),
                _ => None,
            })
        {
            sample.configuration = Some(config);
        }
        let generation = record.description.map(|d| d.generation);
        if let Some(open) = previous {
            if let Coding::Field(next) = &coding
                && open.matches(next, &sample, generation, graph)
            {
                return open.complete(
                    record,
                    next.slices.iter().copied(),
                    parameters,
                    references,
                    graph,
                );
            }
            open.reject(references, graph);
        }
        let Coding::Field(field) = coding else {
            // PAFF can alternate between whole frames and field pairs. Give
            // both a stable position in the same picture and display index.
            references.observe(frame, None, record.units, record.source, None, parameters);
            let picture = references.picture(frame.id)?;
            let action = graph.push(
                frame.id,
                track,
                sample.configuration,
                ActionKind::Unresolved(MissingDependency::MissingPayload),
                picture.slices.iter().map(|s| s.sub_unit_id).collect(),
            );
            graph.complete(action, None, true);
            return None;
        };
        if field.ends_sequence {
            references.observe(frame, None, record.units, record.source, None, parameters);
            return None;
        }
        // Leave the first sample's PTS navigable. The second sample never
        // gets a separate display. Only a validated pair can be a restart.
        graph.set_restart(frame.id, Restart::Unknown);
        let origin = field.slices.first().copied();
        let action = graph.push(
            frame.id,
            track,
            sample.configuration,
            ActionKind::Unresolved(MissingDependency::MissingPayload),
            field.slices,
        );
        self.0.insert(
            track,
            Arc::new(Pending {
                frame: frame.clone(),
                origin,
                header: field.header,
                sample,
                generation,
                action,
            }),
        );
        None
    }

    pub(super) fn finish(
        &mut self,
        references: &mut ReferenceIndex,
        graph: &mut PresentationIndex,
    ) {
        for (_, field) in std::mem::take(&mut self.0) {
            field.reject(references, graph);
        }
    }

    pub(super) fn pending_start(&self) -> Option<usize> {
        self.0.values().map(|p| p.frame.index).min()
    }

    pub(super) fn prefix_unchanged(
        &self,
        before: &PresentationIndex,
        after: &PresentationIndex,
    ) -> bool {
        self.0.values().all(|p| {
            before.action(p.action) == after.action(p.action)
                && before.restart(p.frame.id) == after.restart(p.frame.id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{AnalysisSession, ReferenceLists, SampleDescription, TrackAnalyzers};

    fn record<'a>(s: &'a AnalysisSession, frame: &'a MediaFrame) -> RecordContext<'a> {
        RecordContext {
            format: s.format,
            frame,
            source: &s.source,
            units: &s.sub_units,
            projected: None,
            sample: frame.kind != FrameKind::Config,
            exclude_clock: false,
            epoch: Some(2),
            description: Some(SampleDescription {
                index: 1,
                generation: 4,
                supported: true,
                inspection_only: false,
                has_configuration: true,
                in_band: false,
            }),
        }
    }

    fn lists(index: &TrackAnalyzers) -> &dyn ReferenceLists {
        index
            .video(crate::codecs::AVC_ID)
            .unwrap()
            .references()
            .unwrap()
    }

    fn pending() -> (AnalysisSession, TrackAnalyzers, PresentationIndex) {
        let data = include_bytes!("../../../../decode/tests/paff-samples.mp4");
        let s = crate::Inputs::from_bytes("fields.mp4", data.as_slice().into(), None).unwrap();
        let mut index = crate::index::analyzers();
        let mut graph = PresentationIndex::default();
        for id in [FrameId(0), FrameId(1)] {
            assert_eq!(
                index
                    .observe(record(&s, s.frame(id).unwrap()), &mut graph)
                    .unwrap()
                    .recovered_key,
                None
            );
        }
        assert_eq!(index.pending_start(&graph), Some(1));
        assert_eq!(graph.restart(FrameId(1)), Restart::Unknown);
        assert!(lists(&index).picture(FrameId(1)).is_none());
        assert!(lists(&index).failure(FrameId(1)).is_none());
        assert!(graph.pictures().is_empty());
        (s, index, graph)
    }

    fn assert_unpaired(index: &TrackAnalyzers, graph: &PresentationIndex) {
        let error = lists(index).failure(FrameId(1)).unwrap();
        assert!(yams_diagnostics::find_source::<MissingField>(error).is_some());
        assert_eq!(
            graph.actions_for_record(FrameId(1)).next().unwrap().kind,
            ActionKind::Unresolved(MissingDependency::UnpairedField)
        );
        assert_eq!(graph.restart(FrameId(1)), Restart::Unknown);
        assert!(graph.pictures().is_empty());
        assert!(graph.displays().is_empty());
    }

    #[test]
    fn split_fields_complete_only_in_the_new_snapshot_and_respect_hidden_output() {
        let (s, mut index, mut graph) = pending();
        let first = FrameId(1);
        let second = FrameId(2);
        graph.suppress_output(first);
        let mut old = index.clone();
        let mut before = graph.clone();
        assert!(old.prefix_unchanged(&before, &graph));
        assert_eq!(
            index
                .observe(record(&s, s.frame(second).unwrap()), &mut graph)
                .unwrap()
                .recovered_key,
            Some(first)
        );
        assert!(!old.prefix_unchanged(&before, &graph));
        assert_eq!(index.pending_start(&graph), None);
        assert_eq!(graph.restart(first), Restart::Candidate);
        assert_eq!(graph.restart(second), Restart::Dependent);
        assert_eq!(graph.has_display(first), Some(false));
        assert_eq!(graph.has_display(second), Some(false));
        assert_eq!(graph.continuation_of(s.frame(first).unwrap()), None);
        assert_eq!(graph.continuation_of(s.frame(second).unwrap()), Some(first));
        assert!(lists(&index).picture(first).unwrap().field_pair());
        assert_eq!(graph.pictures().len(), 1);
        let incomplete = old.clone();
        let pending_graph = before.clone();
        old.finish(&mut before);
        assert!(!incomplete.prefix_unchanged(&pending_graph, &before));
        assert_eq!(old.pending_start(&before), None);
        assert_unpaired(&old, &before);
        index.finish(&mut graph);
        assert!(lists(&index).failure(first).is_none());
    }

    #[test]
    fn split_fields_never_cross_damage_or_a_new_sample_description_or_epoch() {
        let (s, pending, before) = pending();
        let second = s.frame(FrameId(2)).unwrap();
        let mut damaged = second.clone();
        damaged.is_corrupted = true;
        let mut new_description = record(&s, second);
        new_description.description.as_mut().unwrap().index += 1;
        let mut new_generation = record(&s, second);
        new_generation.description.as_mut().unwrap().generation += 1;
        let mut new_epoch = record(&s, second);
        new_epoch.epoch = Some(3);
        for next in [
            record(&s, &damaged),
            new_description,
            new_generation,
            new_epoch,
        ] {
            let mut index = pending.clone();
            let mut graph = before.clone();
            assert_eq!(index.observe(next, &mut graph).unwrap().recovered_key, None);
            index.finish(&mut graph);
            assert!(!pending.prefix_unchanged(&before, &graph));
            assert_unpaired(&index, &graph);
            assert!(lists(&index).failure(second.id).is_some());
            assert!(graph.continuation_of(second).is_none());
        }
    }
}
