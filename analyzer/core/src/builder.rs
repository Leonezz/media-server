use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    AnalysisSession, ByteSource, DiagnosticId, DiagnosticIssue, DoctorConfig, InputFormat,
    StreamDoctor, index::SessionIndex, ingest::IngestDraft,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrigin {
    Recording,
    LiveTransport,
    ReconstructedFlv,
}

/// A source retains its identity across snapshots. Entity IDs are dense within that source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceId(u64);

/// Consume an append-only draft. Files finish once and live captures publish immutable snapshots.
/// Start a new builder when replacing or evicting the already analyzed prefix.
#[derive(Debug)]
pub struct SessionBuilder {
    source_id: SourceId,
    origin: SessionOrigin,
    format: InputFormat,
    revision: u64,
    frames_seen: usize,
    packets_seen: usize,
    doctor: StreamDoctor,
    issues: Vec<DiagnosticIssue>,
    replay_pending: bool,
}

impl SessionBuilder {
    pub fn new(format: InputFormat, origin: SessionOrigin) -> Self {
        static NEXT_SOURCE: AtomicU64 = AtomicU64::new(1);
        Self {
            source_id: SourceId(NEXT_SOURCE.fetch_add(1, Ordering::Relaxed)),
            origin,
            format,
            revision: 0,
            frames_seen: 0,
            packets_seen: 0,
            doctor: StreamDoctor::default(),
            issues: Vec::new(),
            replay_pending: false,
        }
    }

    /// Replay the retained prefix after late loss reports. Multiple reports between
    /// publications only require one replay. Replacing or evicting already published
    /// events (which can remove existing issues) requires a new builder.
    pub fn reset_diagnostics(&mut self) {
        self.replay_pending = true;
    }

    fn advance(&mut self, draft: &mut IngestDraft) {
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
        let before_frames = self.issues.len();
        self.doctor.push_frames(
            &draft.tracks,
            &mut draft.frames[self.frames_seen..],
            &DoctorConfig::default(),
            &mut self.issues,
        );
        for issue in &mut self.issues[before_frames..] {
            issue.packet_id = None;
        }
        let before_packets = self.issues.len();
        self.doctor
            .push_packets(&draft.packets[self.packets_seen..], &mut self.issues);
        for issue in &mut self.issues[before_packets..] {
            issue.frame_id = None;
        }
        if !previous.is_empty() {
            // A replay visits all frames before all packets. Preserve the IDs that
            // existing issue anchors refer to and append newly discovered events.
            let old_ids: HashMap<_, _> = previous
                .iter()
                .map(|d| ((d.code.as_str(), d.frame_id, d.packet_id), d.id.0))
                .collect();
            self.issues.sort_by_cached_key(|d| {
                old_ids
                    .get(&(d.code.as_str(), d.frame_id, d.packet_id))
                    .map_or((true, d.id.0), |&id| (false, id))
            });
            for (index, issue) in self.issues.iter_mut().enumerate() {
                issue.id = DiagnosticId(index as u32);
            }
        }
        self.frames_seen = draft.frames.len();
        self.packets_seen = draft.packets.len();
        self.revision += 1;
    }

    pub fn snapshot(&mut self, source: ByteSource, draft: &mut IngestDraft) -> AnalysisSession {
        self.advance(draft);
        self.publish(source, draft.clone(), self.issues.clone())
    }

    pub fn finish(mut self, source: ByteSource, mut draft: IngestDraft) -> AnalysisSession {
        self.advance(&mut draft);
        let issues = std::mem::take(&mut self.issues);
        self.publish(source, draft, issues)
    }

    fn publish(
        &self,
        source: ByteSource,
        draft: IngestDraft,
        mut diagnostics: Vec<DiagnosticIssue>,
    ) -> AnalysisSession {
        // An incomplete transport packet can acquire a frame link after the rule fired.
        for issue in &mut diagnostics {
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
        }
        let index = SessionIndex::build(self.format, &draft, &diagnostics);
        let summary = index.summary(self.format, source.len(), &draft, &diagnostics);
        AnalysisSession {
            source_id: self.source_id,
            revision: self.revision,
            origin: self.origin,
            name: source.display_name().to_owned(),
            source,
            format: self.format,
            container_header_range: draft.container_header_range,
            tracks: draft.tracks,
            frames: draft.frames,
            sub_units: draft.sub_units,
            packets: draft.packets,
            signaling: draft.signaling,
            state_events: Vec::new(),
            diagnostics,
            summary,
            index,
            frame_times: draft.frame_times,
        }
    }
}
