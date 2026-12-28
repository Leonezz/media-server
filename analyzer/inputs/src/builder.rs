use crate::index::BuiltinSession;
use crate::{
    AnalysisSession, ByteSource, DiagnosticId, DiagnosticIssue, DoctorConfig, InputFormat,
    SnapshotVec, StreamDoctor, index::SessionIndex, ingest::IngestDraft,
};
use analyzer_core::{Publication, SessionOrigin, SourceId};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

/// The projected frames and their export plan form one immutable view.
struct IndexedRecords {
    index: SessionIndex,
    frames: SnapshotVec<crate::MediaFrame>,
    stable_prefix: bool,
}

/// Consume an append-only draft. Files finish once and live captures publish immutable snapshots.
/// Start a new builder when replacing or evicting the already analyzed prefix.
#[derive(Debug)]
pub struct SessionBuilder {
    source_id: SourceId,
    analyzers: crate::TrackAnalyzers,
    origin: SessionOrigin,
    format: InputFormat,
    revision: u64,
    frames_seen: usize,
    container_issues_seen: usize,
    packets_seen: usize,
    doctor: StreamDoctor,
    issues: Vec<DiagnosticIssue>,
    replay_pending: bool,
    published: Option<AnalysisSession>,
}

impl SessionBuilder {
    pub fn new(format: InputFormat, origin: SessionOrigin) -> Self {
        Self::with_analyzers(format, origin, crate::analyzers())
    }
    pub fn with_analyzers(
        format: InputFormat,
        origin: SessionOrigin,
        analyzers: crate::TrackAnalyzers,
    ) -> Self {
        Self {
            analyzers,
            source_id: SourceId::allocate(),
            origin,
            format,
            revision: 0,
            frames_seen: 0,
            container_issues_seen: 0,
            packets_seen: 0,
            doctor: StreamDoctor::default(),
            issues: Vec::new(),
            replay_pending: false,
            published: None,
        }
    }

    fn has_packet_arrivals(&self) -> bool {
        self.origin != SessionOrigin::Recording
            || matches!(self.format, crate::formats::PCAP | crate::formats::PCAP_NG)
    }

    /// Replay the retained prefix after late loss reports. Multiple reports between
    /// publications only require one replay. Replacing or evicting already published
    /// events (which can remove existing issues) requires a new builder.
    pub fn reset_diagnostics(&mut self) {
        self.mark_prefix_changed();
        self.replay_pending = true;
    }

    /// A late frame/packet association invalidates the indexes and projections
    /// derived from that prefix, but does not change the diagnostic rules.
    pub fn mark_prefix_changed(&mut self) {
        self.published = None;
    }

    fn can_extend(s: &AnalysisSession, source: &ByteSource, draft: &IngestDraft) -> bool {
        s.container_header_range == draft.container_header_range
            && draft.tracks.starts_with(&s.tracks)
            && s.sub_units.len() <= draft.sub_units.len()
            && s.transport.len() <= draft.transport.len()
            && s.signaling.len() <= draft.signaling.len()
            && s.source.len() <= source.len()
    }

    fn matches_published(s: &AnalysisSession, source: &ByteSource, draft: &IngestDraft) -> bool {
        s.capture == draft.capture
            && s.container_header_range == draft.container_header_range
            && s.tracks == draft.tracks
            && s.frames.len() == draft.frames.len()
            && s.packets.len() == draft.packets.len()
            && s.sub_units.len() == draft.sub_units.len()
            && s.transport.len() == draft.transport.len()
            && s.signaling.len() == draft.signaling.len()
            && s.source.len() == source.len()
    }

    fn build_diagnostics(
        &self,
        draft: &IngestDraft,
        base: Option<&AnalysisSession>,
    ) -> (SnapshotVec<DiagnosticIssue>, bool) {
        let mut diagnostics = base.map(|s| s.diagnostics.clone()).unwrap_or_default();
        let mut stable = true;
        for issue in &self.issues[diagnostics.len()..] {
            let linked = link_issue(issue.clone(), draft);
            if let Some(s) = base
                && (linked.frame_id.is_some_and(|id| s.frame(id).is_some())
                    || linked.packet_id.is_some_and(|id| s.packet(id).is_some()))
            {
                // The old media rows acquire a new issue marker.
                stable = false;
            }
            diagnostics.push(linked);
        }
        (diagnostics, stable)
    }

    fn advance(
        &mut self,
        source: &ByteSource,
        draft: &mut IngestDraft,
        index: &SessionIndex,
        finalize: bool,
    ) {
        let previous = if std::mem::take(&mut self.replay_pending) {
            self.frames_seen = 0;
            self.container_issues_seen = 0;
            self.packets_seen = 0;
            self.doctor = StreamDoctor::default();
            std::mem::take(&mut self.issues)
        } else {
            Vec::new()
        };
        // Keep just the rule's originating entity internally. A frame's first packet
        // may change as earlier fragments arrive, and a packet may gain a frame.
        let before_frames = self.issues.len();
        let config = DoctorConfig::default();
        let context = crate::doctor::DoctorContext {
            origin: self.origin,
            format: self.format,
            source,
            index,
            containers: &draft.container_configs,
            frame_times: &draft.frame_times,
        };
        // A split picture remains inspectable, but must not establish a
        // recovery point in the doctor before its payload is known.
        let ready = index
            .analyzers
            .pending_start(&index.navigation.presentation)
            .unwrap_or(draft.frames.len());
        self.doctor.push_indexed_frames(
            &draft.tracks,
            draft
                .frames
                .tail_mut(self.frames_seen)
                .take(ready - self.frames_seen),
            &config,
            Some(&context),
            &mut self.issues,
        );
        if finalize {
            self.doctor.finish(&config, &mut self.issues);
        }
        // Keep the offending slice's packet for raw Annex B and MPEG-PS.
        // In PS the ingester tracks the first PES carrying the slice bytes.
        if !self.format.uses_start_codes() {
            for issue in &mut self.issues[before_frames..] {
                issue.packet_id = None;
            }
        }
        let before_packets = self.issues.len();
        if self.packets_seen == 0 {
            draft.container_configs.ivf.report_clock(&mut self.issues);
        }
        self.doctor
            .push_packets(draft.packets.range(self.packets_seen..), &mut self.issues);
        for issue in &mut self.issues[before_packets..] {
            issue.frame_id = None;
        }
        let physical = &draft.container_configs.issues;
        for issue in physical.range(self.container_issues_seen..) {
            let mut issue = issue.clone();
            issue.id = DiagnosticId(self.issues.len() as u32);
            self.issues.push(issue);
        }
        self.container_issues_seen = physical.len();
        if !previous.is_empty() {
            // Late damage can replace a missing-reference warning with a
            // corruption error. Reserve surviving anchors before filling gaps
            // with new events, since IDs are dense offsets in each snapshot.
            let len = self.issues.len();
            let mut old_ids: HashMap<_, VecDeque<usize>> = HashMap::new();
            for d in &previous {
                let id = d.id.0 as usize;
                if id < len {
                    old_ids
                        .entry((d.code.as_str(), d.frame_id, d.packet_id))
                        .or_default()
                        .push_back(id);
                }
            }
            let mut reserved = vec![false; len];
            let assigned: Vec<Option<usize>> = self
                .issues
                .iter()
                .map(|d| {
                    let id = old_ids
                        .get_mut(&(d.code.as_str(), d.frame_id, d.packet_id))
                        .and_then(VecDeque::pop_front)?;
                    reserved[id] = true;
                    Some(id)
                })
                .collect();
            let mut free = (0..len).filter(|&id| !reserved[id]);
            for (issue, saved) in self.issues.iter_mut().zip(assigned) {
                let id = saved.or_else(|| free.next()).expect("one ID per issue");
                issue.id = DiagnosticId(id as u32);
            }
            self.issues.sort_unstable_by_key(|d| d.id);
        }
        self.frames_seen = ready;
        self.packets_seen = draft.packets.len();
        self.revision += 1;
    }

    /// For producers that may have completed links in already published records.
    pub fn snapshot(
        &mut self,
        source: ByteSource,
        draft: &mut IngestDraft,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        self.mark_prefix_changed();
        self.snapshot_appended(source, draft)
    }

    /// Fast path for an append-only producer. Call mark_prefix_changed() before
    /// publishing late links and reset_diagnostics() for late corruption.
    pub fn snapshot_appended(
        &mut self,
        source: ByteSource,
        draft: &mut IngestDraft,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        self.snapshot_observed(source, draft, &mut ())
    }

    pub fn snapshot_final(
        &mut self,
        source: ByteSource,
        draft: &mut IngestDraft,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        self.snapshot_observed_inner(source, draft, &mut (), true)
    }

    pub fn finish_diagnostics_if_changed(
        &mut self,
        source: ByteSource,
        draft: &mut IngestDraft,
    ) -> crate::AnalyzerResult<Option<AnalysisSession>> {
        if self.replay_pending
            || self.container_issues_seen != draft.container_configs.issues.len()
            || self.frames_seen != draft.frames.len()
            || self.packets_seen != draft.packets.len()
            || self
                .published
                .as_ref()
                .is_none_or(|s| !Self::matches_published(s, &source, draft))
        {
            return self.snapshot_final(source, draft).map(Some);
        }
        let before = self.issues.len();
        self.doctor
            .finish(&DoctorConfig::default(), &mut self.issues);
        if self.issues.len() == before {
            return Ok(None);
        }
        if !self.format.uses_start_codes() {
            for issue in &mut self.issues[before..] {
                issue.packet_id = None;
            }
        }
        self.revision += 1;
        let previous = self.published.take();
        let base = previous
            .as_ref()
            .filter(|s| Self::can_extend(s, &source, draft));
        let snapshot = base.expect("checked extendable snapshot above");
        let index = IndexedRecords {
            index: snapshot
                .builtin()
                .expect("published by this builder")
                .clone(),
            frames: snapshot.frames.clone(),
            stable_prefix: true,
        };
        let (diagnostics, stable) = self.build_diagnostics(draft, base);
        let session = self.publish(source, draft.clone(), index, diagnostics, base, stable);
        self.published = Some(session.clone());
        Ok(Some(session))
    }

    pub(crate) fn snapshot_observed(
        &mut self,
        source: ByteSource,
        draft: &mut IngestDraft,
        observer: &mut dyn crate::IndexObserver,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        self.snapshot_observed_inner(source, draft, observer, false)
    }

    fn snapshot_observed_inner(
        &mut self,
        source: ByteSource,
        draft: &mut IngestDraft,
        observer: &mut dyn crate::IndexObserver,
        finalize: bool,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        let previous = self.published.take();
        let base = previous
            .as_ref()
            .filter(|s| Self::can_extend(s, &source, draft));
        let revision = self.revision;
        let index = match self.index_records(&source, draft, base, observer, finalize) {
            Ok(index) => index,
            Err(error) => {
                // A provider can reject the append before the doctor runs.
                // Cancellation after diagnostics requires replay on the next
                // attempt, but a failed attempt never publishes a revision.
                if self.revision != revision {
                    self.revision = revision;
                    self.reset_diagnostics();
                } else {
                    self.published = previous;
                }
                return Err(error);
            }
        };
        let (diagnostics, stable) = self.build_diagnostics(draft, base);
        let session = self.publish(source, draft.clone(), index, diagnostics, base, stable);
        self.published = Some(session.clone());
        Ok(session)
    }

    pub fn finish(
        self,
        source: ByteSource,
        draft: IngestDraft,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        self.finish_observed(source, draft, &mut ())
    }
    /// Publish fixture diagnostics through the same indexes as a recording.
    #[cfg(feature = "test-support")]
    pub fn finish_with_diagnostics(
        mut self,
        source: ByteSource,
        mut draft: IngestDraft,
        diagnostics: SnapshotVec<DiagnosticIssue>,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        let index = self.index_records(&source, &mut draft, None, &mut (), true)?;
        Ok(self.publish(source, draft, index, diagnostics, None, false))
    }

    pub fn finish_observed(
        mut self,
        source: ByteSource,
        mut draft: IngestDraft,
        observer: &mut dyn crate::IndexObserver,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        let previous = self.published.take();
        let base = previous
            .as_ref()
            .filter(|s| Self::can_extend(s, &source, &draft));
        let index = self.index_records(&source, &mut draft, base, observer, true)?;
        let (diagnostics, stable) = self.build_diagnostics(&draft, base);
        Ok(self.publish(source, draft, index, diagnostics, base, stable))
    }

    fn index_records(
        &mut self,
        source: &ByteSource,
        draft: &mut IngestDraft,
        base: Option<&AnalysisSession>,
        observer: &mut dyn crate::IndexObserver,
        finalize: bool,
    ) -> crate::AnalyzerResult<IndexedRecords> {
        let mut index = SessionIndex::build_media(
            self.format,
            self.has_packet_arrivals(),
            &self.analyzers,
            source,
            draft,
            base,
            observer,
        )?;
        observer.checkpoint(crate::IndexPhase::Diagnostics)?;
        if finalize {
            index.analyzers.finish(&mut index.navigation.presentation);
        }
        let diagnosed = self.frames_seen;
        self.advance(source, draft, &index, finalize);

        // Project rejected headers onto the snapshot, never the capture.
        // Export and publication must see the same flags, including when a
        // different track holds up the doctor at an earlier pending record.
        let mut frames = draft.frames.clone();
        let rejected = &index.navigation.presentation.rejected;
        for &id in rejected {
            let frame = &mut frames[id.0 as usize];
            frame.is_corrupted = true;
            frame.is_error_propagated = false;
        }
        let mut stable_prefix = true;
        if let Some(old) = base {
            let advanced = diagnosed..self.frames_seen.min(old.frames.len());
            let newly_rejected = rejected
                .range(old.presentation().rejected.len()..)
                .map(|id| id.0 as usize)
                .filter(|&i| i < old.frames.len() && !advanced.contains(&i));
            for i in advanced.clone().chain(newly_rejected) {
                let (before, after) = (&old.frames[i], &frames[i]);
                // Delayed damage can change an existing row without a new issue.
                stable_prefix &= before.is_corrupted == after.is_corrupted
                    && before.is_error_propagated == after.is_error_propagated;
                index.export.reconcile_damage(self.format, before, after);
            }
        }
        for frame in frames.range(base.map_or(0, |s| s.frames.len())..) {
            if frame.index.is_multiple_of(128) {
                observer.checkpoint(crate::IndexPhase::Diagnostics)?;
            }
            index.export.push(
                self.format,
                source,
                frame,
                draft.container_configs.mp4.frames.get(&frame.id),
            );
        }
        Ok(IndexedRecords {
            index,
            frames,
            stable_prefix,
        })
    }

    fn publish(
        &self,
        source: ByteSource,
        mut draft: IngestDraft,
        records: IndexedRecords,
        diagnostics: SnapshotVec<DiagnosticIssue>,
        base: Option<&AnalysisSession>,
        stable: bool,
    ) -> AnalysisSession {
        let IndexedRecords {
            mut index,
            frames,
            stable_prefix: stable_frames,
        } = records;
        index
            .navigation
            .append_issues(diagnostics.range(base.map_or(0, |s| s.diagnostics.len())..));
        draft.frames = frames;
        index
            .navigation
            .set_diagnostic_groups(crate::doctor::group_diagnostics_for_records(
                diagnostics.iter(),
                &draft.frames,
                &draft.packets,
            ));

        index.resolve_video_preview(&mut draft);
        let summary = index.navigation.summary(
            self.format,
            source.len(),
            &draft,
            draft
                .container_configs
                .mp4
                .duration_ms()
                .or(draft.container_configs.matroska.duration_ms),
            self.format.profile.clocks == crate::Clocks::Presentation,
        );
        let stable_prefix = base.filter(|s| {
            stable
                && stable_frames
                && s.builtin().is_some_and(|prev| {
                    prev.analyzers
                        .prefix_unchanged(s.presentation(), &index.navigation.presentation)
                })
        });
        index.container_configs = std::mem::take(&mut draft.container_configs);
        Publication {
            source_id: self.source_id,
            revision: self.revision,
            origin: self.origin,
            has_packet_arrivals: self.has_packet_arrivals(),
            format: self.format,
            queries: Arc::new(index),
        }
        .publish(source, draft, diagnostics, summary, stable_prefix)
    }
}

// Keep the rule's original anchor in SessionBuilder. An incomplete transport
// packet can acquire a frame link after the rule fired, or a new first fragment.
fn link_issue(mut issue: DiagnosticIssue, draft: &IngestDraft) -> DiagnosticIssue {
    if issue.frame_id.is_none() {
        issue.frame_id = issue
            .packet_id
            .and_then(|p| draft.packets.get(p.0 as usize)?.frame_id);
    }
    if issue.packet_id.is_none() {
        issue.packet_id = issue
            .frame_id
            .and_then(|f| draft.frames.get(f.0 as usize)?.packet_ids.first().copied());
    }
    issue
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameId, formats::MP4, ingest::ingest_source};

    #[test]
    fn hevc_pairing_survives_reindexing_after_propagated_damage() {
        let bytes = include_bytes!("../../decode/tests/field-dual.mp4");
        let source = ByteSource::from_bytes("fields.mp4", bytes.as_slice().into());
        let mut draft = ingest_source(&source, MP4).unwrap();
        // Use the second track's header slot for a damaged key before a
        // non-sync IRAP on the first track. The coded sequence can restart
        // even though the container doesn't announce another sync sample.
        draft.frames[1].track_id = draft.frames[2].track_id;
        draft.frames[1].kind = crate::FrameKind::VideoKey;
        draft.frames[1].is_corrupted = true;
        draft.frames[1].sub_units = Default::default();
        draft.frames[2].kind = crate::FrameKind::VideoDelta;
        let mut builder = SessionBuilder::new(MP4, SessionOrigin::Recording);
        let once = SessionBuilder::new(MP4, SessionOrigin::Recording)
            .finish(source.clone(), draft.clone())
            .unwrap();
        let first = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let second = FrameId(4);
        assert!(first.frames[4].is_error_propagated);
        assert!(first.presentation().field_pair(second).is_some());
        assert_eq!(first.presentation().has_display(second), Some(false));
        builder.mark_prefix_changed();
        let linked = builder.snapshot_final(source.clone(), &mut draft).unwrap();
        builder.reset_diagnostics();
        let replayed = builder.snapshot_final(source, &mut draft).unwrap();
        for after in [&linked, &replayed] {
            for frame in once.frames.iter() {
                let id = frame.id;
                assert_eq!(
                    after.presentation().field_pair(id),
                    once.presentation().field_pair(id),
                    "{id:?}"
                );
                assert_eq!(
                    after.presentation().has_display(id),
                    once.presentation().has_display(id),
                    "{id:?}"
                );
                assert_eq!(
                    after.frame(id).unwrap().is_error_propagated,
                    frame.is_error_propagated
                );
            }
        }
    }

    #[test]
    fn hevc_releasing_a_pending_field_republishes_silent_damage_on_another_track() {
        // field-tff.mp4 remuxed with -map 0:v -map 0:v -c copy -tag:v hvc1
        // -t 0.08 -use_editlist 0 -video_track_timescale 24000.
        let bytes = include_bytes!("../../decode/tests/field-dual.mp4");
        let source = ByteSource::from_bytes("fields.mp4", bytes.as_slice().into());
        let mut draft = ingest_source(&source, MP4).unwrap();
        // The two configurations precede the two keyframes. Both POC 3
        // pictures arrive before POC 2. Damage on track 1 was already
        // reported while track 0 still holds the progress of the doctor.
        let _ = draft.frames.split_off(6);
        assert_eq!(draft.frames[3].kind, crate::FrameKind::VideoKey);
        assert_eq!(draft.frames[3].track_id, draft.frames[5].track_id);
        assert_ne!(draft.frames[4].track_id, draft.frames[5].track_id);
        draft.frames[3].is_corrupted = true;
        let mut builder = SessionBuilder::new(MP4, SessionOrigin::Recording);
        let before = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        assert_eq!(builder.frames_seen, 4);
        assert!(!before.frames[5].is_error_propagated);
        let once = SessionBuilder::new(MP4, SessionOrigin::Recording)
            .finish(source.clone(), draft.clone())
            .unwrap();
        let after = builder.snapshot_final(source, &mut draft).unwrap();
        assert_eq!(builder.frames_seen, 6);
        assert!(after.frames[5].is_error_propagated);
        assert!(!before.frames[5].is_error_propagated);
        assert!(
            after.diagnostics.iter().eq(before.diagnostics.iter()),
            "{:?}",
            after.diagnostics
        );
        assert_eq!(after.append_base_revision(), None);
        let clip = crate::ExportRange {
            start_frame: 5,
            end_frame: 5,
            snap_to_gop_idr: false,
        };
        before.export_plan(clip).unwrap();
        let error = after.export_plan(clip).unwrap_err();
        assert_eq!(
            error.to_string(),
            once.export_plan(clip).unwrap_err().to_string()
        );
        assert!(
            matches!(error, crate::AnalyzerError::InvalidRange(ref message) if message.contains("sample #5")),
            "{error}"
        );
        // Correcting the index in the second snapshot must not affect the first.
        before.export_plan(clip).unwrap();
    }

    #[test]
    fn hevc_dormant_track_releases_pending_diagnostics_at_the_capture_bound() {
        use crate::{FrameKind, TrackId};
        let bytes = include_bytes!("../../decode/tests/field-tff.mp4");
        let source = ByteSource::from_bytes("fields.mp4", bytes.as_slice().into());
        let mut draft = ingest_source(&source, MP4).unwrap();
        let _ = draft.frames.split_off(3);
        let mut other = draft.tracks[0].clone();
        other.id = TrackId(1);
        draft.tracks.push(other);
        let mut signal = draft.frames[0].clone();
        signal.track_id = TrackId(1);
        signal.kind = FrameKind::Signaling;
        signal.packet_ids.clear();
        signal.sub_units.clear();
        let mut builder = SessionBuilder::new(MP4, SessionOrigin::Recording);
        for count in [2 + 511, 2 + 512] {
            while draft.frames.len() < count {
                signal.index = draft.frames.len();
                signal.id = FrameId(signal.index as u32);
                draft.frames.push(signal.clone());
            }
            let snapshot = builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap();
            assert_eq!(builder.frames_seen, if count == 513 { 2 } else { count });
            assert_eq!(snapshot.presentation().has_display(FrameId(2)), None);
        }
    }

    #[test]
    fn hevc_late_first_field_delays_only_the_unsettled_diagnostic_suffix() {
        let bytes = include_bytes!("../../decode/tests/field-tff.mp4");
        let source = ByteSource::from_bytes("fields.mp4", bytes.as_slice().into());
        let full = ingest_source(&source, MP4).unwrap();
        let mut draft = full.clone();
        let mut tail = draft.frames.split_off(3).into_iter();
        let mut builder = SessionBuilder::new(MP4, SessionOrigin::Recording);
        let before = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        // Record 2 (POC 3) can still lose its display when POC 2 arrives.
        assert_eq!(builder.frames_seen, 2);
        assert_eq!(before.presentation().has_display(FrameId(2)), None);
        draft.frames.push(tail.next().unwrap());
        let after = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        assert_eq!(builder.frames_seen, 4);
        assert_eq!(after.presentation().has_display(FrameId(2)), Some(false));
        assert_eq!(before.presentation().has_display(FrameId(2)), None);
        assert_eq!(after.append_base_revision(), None);
        for frame in tail {
            draft.frames.push(frame);
            builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap();
        }
        let done = builder.snapshot_final(source.clone(), &mut draft).unwrap();
        assert_eq!(builder.frames_seen, full.frames.len());
        let once = SessionBuilder::new(MP4, SessionOrigin::Recording)
            .finish(source.clone(), full.clone())
            .unwrap();
        assert!(done.diagnostics.iter().eq(once.diagnostics.iter()));
        for frame in done.frames.iter() {
            assert_eq!(
                done.presentation().field_pair(frame.id),
                once.presentation().field_pair(frame.id)
            );
        }
        // A capture can end between the two fields in decode order.
        let mut cut = full;
        let _ = cut.frames.split_off(3);
        let mut builder = SessionBuilder::new(MP4, SessionOrigin::Recording);
        builder.snapshot_appended(source.clone(), &mut cut).unwrap();
        let end = builder.snapshot_final(source, &mut cut).unwrap();
        assert_eq!(builder.frames_seen, 3);
        assert_eq!(end.presentation().has_display(FrameId(2)), None);
    }
}
