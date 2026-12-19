use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    AnalysisSession, ByteSource, DiagnosticId, DiagnosticIssue, DoctorConfig, InputFormat,
    MediaFrame, PacketRecord, SnapshotVec, StreamDoctor, index::SessionIndex, ingest::IngestDraft,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrigin {
    Recording,
    LiveTransport,
    ReconstructedFlv,
}

/// A source retains its identity across snapshots. Entity IDs are dense within that source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub struct SourceId(u64);

/// Consume an append-only draft. Files finish once and live captures publish immutable snapshots.
/// Start a new builder when replacing or evicting the already analyzed prefix.
#[derive(Debug)]
pub struct SessionBuilder {
    source_id: SourceId,
    origin: SessionOrigin,
    format: InputFormat,
    doctor_config: DoctorConfig,
    revision: u64,
    frames_seen: usize,
    packets_seen: usize,
    doctor: StreamDoctor,
    issues: Vec<DiagnosticIssue>,
    replay_pending: bool,
    published: Option<AnalysisSession>,
}

impl SessionBuilder {
    pub fn new(format: InputFormat, origin: SessionOrigin) -> Self {
        static NEXT_SOURCE: AtomicU64 = AtomicU64::new(1);
        Self {
            source_id: SourceId(NEXT_SOURCE.fetch_add(1, Ordering::Relaxed)),
            origin,
            format,
            doctor_config: DoctorConfig::for_origin(origin),
            revision: 0,
            frames_seen: 0,
            packets_seen: 0,
            doctor: StreamDoctor::default(),
            issues: Vec::new(),
            replay_pending: false,
            published: None,
        }
    }

    pub fn with_doctor_config(mut self, config: DoctorConfig) -> Self {
        self.doctor_config = config;
        self
    }

    fn has_packet_arrivals(&self) -> bool {
        self.origin != SessionOrigin::Recording
            || matches!(self.format, InputFormat::Pcap | InputFormat::PcapNg)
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

    fn advance(&mut self, draft: &mut IngestDraft, index: &SessionIndex) {
        let previous = if std::mem::take(&mut self.replay_pending) {
            self.frames_seen = 0;
            self.packets_seen = 0;
            self.doctor = StreamDoctor::default();
            std::mem::take(&mut self.issues)
        } else {
            Vec::new()
        };
        // Keep just the rule's originating entity internally. A frame's first packet
        // may change as earlier fragments arrive, and a packet may gain a frame.
        evaluate_diagnostics(
            &mut self.doctor,
            self.format,
            &draft.tracks,
            draft.frames.tail_mut(self.frames_seen),
            &index.references,
            &draft.container_configs.mp4,
            self.packets_seen == 0,
            draft.packets.range(self.packets_seen..),
            &self.doctor_config,
            &mut self.issues,
        );
        if !previous.is_empty() {
            // Late damage can replace a missing-reference warning with a
            // corruption error. Reserve surviving anchors before filling gaps
            // with new events, since IDs are dense offsets in each snapshot.
            let old_ids: HashMap<_, _> = previous
                .iter()
                .map(|d| ((d.code.as_str(), d.frame_id, d.packet_id), d.id.0 as usize))
                .collect();
            let len = self.issues.len();
            let old_id = |d: &DiagnosticIssue| {
                old_ids
                    .get(&(d.code.as_str(), d.frame_id, d.packet_id))
                    .copied()
                    .filter(|&id| id < len)
            };
            let mut reserved = vec![false; len];
            for id in self.issues.iter().filter_map(old_id) {
                reserved[id] = true;
            }
            let mut free = (0..len).filter(|&id| !reserved[id]);
            for issue in &mut self.issues {
                let id = old_id(issue)
                    .or_else(|| free.next())
                    .expect("one ID per issue");
                issue.id = DiagnosticId(id as u32);
            }
            self.issues.sort_unstable_by_key(|d| d.id);
        }
        self.frames_seen = draft.frames.len();
        self.packets_seen = draft.packets.len();
        self.revision += 1;
    }

    /// For producers that may have completed links in already published records.
    pub fn snapshot(&mut self, source: ByteSource, draft: &mut IngestDraft) -> AnalysisSession {
        self.mark_prefix_changed();
        self.snapshot_appended(source, draft)
    }

    /// Fast path for an append-only producer. Call mark_prefix_changed() before
    /// publishing late links and reset_diagnostics() for late corruption.
    pub fn snapshot_appended(
        &mut self,
        source: ByteSource,
        draft: &mut IngestDraft,
    ) -> AnalysisSession {
        self.snapshot_observed(source, draft, &mut ())
            .expect("an unobserved snapshot cannot be cancelled")
    }

    pub(crate) fn snapshot_observed(
        &mut self,
        source: ByteSource,
        draft: &mut IngestDraft,
        observer: &mut dyn crate::IndexObserver,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        let previous = self.published.take();
        let base = previous.as_ref().filter(|s| {
            s.container_header_range == draft.container_header_range
                && draft.tracks.starts_with(&s.tracks)
                && s.sub_units.len() <= draft.sub_units.len()
                && s.transport.len() <= draft.transport.len()
                && s.signaling.len() <= draft.signaling.len()
                && s.source.len() <= source.len()
        });
        let index = self.index_records(&source, draft, base, observer)?;
        let mut diagnostics = base.map(|s| s.diagnostics.clone()).unwrap_or_default();
        let mut stable = true;
        for issue in &self.issues[diagnostics.len()..] {
            let linked = link_issue_in(issue.clone(), &draft.frames, &draft.packets);
            if let Some(s) = base
                && (linked.frame_id.is_some_and(|id| s.frame(id).is_some())
                    || linked.packet_id.is_some_and(|id| s.packet(id).is_some()))
            {
                // The old media rows acquire a new issue marker.
                stable = false;
            }
            diagnostics.push(linked);
        }
        let session = self.publish(source, draft.clone(), index, diagnostics, base, stable);
        self.published = Some(session.clone());
        Ok(session)
    }

    pub fn finish(self, source: ByteSource, draft: IngestDraft) -> AnalysisSession {
        self.finish_observed(source, draft, &mut ())
            .expect("an unobserved session cannot be cancelled")
    }
    pub fn finish_observed(
        mut self,
        source: ByteSource,
        mut draft: IngestDraft,
        observer: &mut dyn crate::IndexObserver,
    ) -> crate::AnalyzerResult<AnalysisSession> {
        let index = self.index_records(&source, &mut draft, None, observer)?;
        let mut diagnostics = SnapshotVec::default();
        for issue in std::mem::take(&mut self.issues) {
            diagnostics.push(link_issue_in(issue, &draft.frames, &draft.packets));
        }
        Ok(self.publish(source, draft, index, diagnostics, None, false))
    }

    fn index_records(
        &mut self,
        source: &ByteSource,
        draft: &mut IngestDraft,
        base: Option<&AnalysisSession>,
        observer: &mut dyn crate::IndexObserver,
    ) -> crate::AnalyzerResult<SessionIndex> {
        let mut index = SessionIndex::build_media(
            self.format,
            self.has_packet_arrivals(),
            source,
            draft,
            base,
            observer,
        )?;
        observer.checkpoint(crate::IndexPhase::Diagnostics)?;
        self.advance(draft, &index);
        // The doctor sets is_error_propagated. Full export blocks and
        // partial blocks must count exactly the same post-diagnostic flags.
        // Incremental publication processes only the newly appended suffix.
        for frame in draft.frames.range(base.map_or(0, |s| s.frames.len())..) {
            if frame.index.is_multiple_of(128) {
                observer.checkpoint(crate::IndexPhase::Diagnostics)?;
            }
            index.export.push(self.format, source, frame);
        }
        Ok(index)
    }

    fn publish(
        &self,
        source: ByteSource,
        draft: IngestDraft,
        mut index: SessionIndex,
        diagnostics: SnapshotVec<DiagnosticIssue>,
        base: Option<&AnalysisSession>,
        stable: bool,
    ) -> AnalysisSession {
        index.append_issues(diagnostics.range(base.map_or(0, |s| s.diagnostics.len())..));
        let summary = index.summary(self.format, source.len(), &draft);
        AnalysisSession {
            stable_revisions: base
                .filter(|_| stable)
                .map_or(self.revision, |s| s.stable_revisions.start)
                ..self.revision,
            source_id: self.source_id,
            revision: self.revision,
            origin: self.origin,
            doctor_config: self.doctor_config,
            has_packet_arrivals: self.has_packet_arrivals(),
            name: source.display_name().to_owned(),
            source,
            format: self.format,
            container_header_range: draft.container_header_range,
            tracks: draft.tracks,
            frames: draft.frames,
            sub_units: draft.sub_units,
            packets: draft.packets,
            transport: draft.transport,
            signaling: draft.signaling,
            diagnostics,
            summary,
            index,
            frame_times: draft.frame_times,
            container_configs: draft.container_configs,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_diagnostics<'a, 'b>(
    doctor: &mut StreamDoctor,
    format: InputFormat,
    tracks: &[crate::MediaTrack],
    frames: impl IntoIterator<Item = &'a mut MediaFrame>,
    references: &crate::index::references::ReferenceIndex,
    mp4_configs: &crate::ingest::mp4::Mp4Records,
    include_box_only: bool,
    packets: impl IntoIterator<Item = &'b PacketRecord>,
    config: &DoctorConfig,
    issues: &mut Vec<DiagnosticIssue>,
) {
    let before_frames = issues.len();
    doctor.push_indexed_frames(tracks, frames, config, Some((references, format)), issues);
    // Annex B has a fixed one-to-one NAL/packet mapping, so retain the
    // offending slice packet even when an AUD or SEI precedes it.
    if !format.is_annex_b() {
        for issue in &mut issues[before_frames..] {
            issue.packet_id = None;
        }
    }
    let before_packets = issues.len();
    if include_box_only {
        mp4_configs.report_box_only(issues);
    }
    doctor.push_packets(packets, issues);
    for issue in &mut issues[before_packets..] {
        issue.frame_id = None;
    }
}

// Keep the rule's original anchor in SessionBuilder. An incomplete transport
// packet can acquire a frame link after the rule fired, or a new first fragment.
pub(crate) fn link_issue_in(
    mut issue: DiagnosticIssue,
    frames: &SnapshotVec<MediaFrame>,
    packets: &SnapshotVec<PacketRecord>,
) -> DiagnosticIssue {
    if issue.frame_id.is_none() {
        issue.frame_id = issue
            .packet_id
            .and_then(|p| packets.get(p.0 as usize)?.frame_id);
    }
    if issue.packet_id.is_none() {
        issue.packet_id = issue
            .frame_id
            .and_then(|f| frames.get(f.0 as usize)?.packet_ids.first().copied());
    }
    issue
}
