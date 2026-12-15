//! Cooperative file indexing. An observer may inspect a complete FLV prefix
//! before EOF, but never gets a draft, a partially written tag, or a view
//! into the not-yet-indexed tail. Other formats publish only complete sessions.
use std::path::Path;

use crate::{
    AnalysisSession, AnalyzerResult, ByteSource, InputFormat, SessionBuilder, SessionOrigin,
    detect_format, ingest,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum IndexPhase {
    #[default]
    Opening,
    Reading {
        offset: usize,
        bytes: usize,
    },
    Packets {
        processed: usize,
        count: usize,
    },
    Linking {
        processed: usize,
        count: usize,
    },
    Diagnostics,
    Preparing,
}

pub trait IndexObserver {
    fn checkpoint(&mut self, _phase: IndexPhase) -> AnalyzerResult<()> {
        Ok(())
    }

    /// Called at complete tag boundaries. Implementations should bound how
    /// many projections they request over the course of one recording.
    fn wants_prefix(
        &mut self,
        _end: usize,
        _bytes: usize,
        _records: usize,
        _last: Option<(crate::TrackId, i64)>,
    ) -> bool {
        false
    }

    fn publish(&mut self, _session: AnalysisSession) -> AnalyzerResult<()> {
        Ok(())
    }
}
impl IndexObserver for () {}

impl AnalysisSession {
    pub fn open_observed(path: &Path, observer: &mut dyn IndexObserver) -> AnalyzerResult<Self> {
        observer.checkpoint(IndexPhase::Opening)?;
        let source = ByteSource::from_file(path)?;
        let format = detect_format(source.as_slice(), Some(path));
        let bytes = source.len();
        observer.checkpoint(IndexPhase::Reading { offset: 0, bytes })?;
        let mut builder = SessionBuilder::new(format, SessionOrigin::Recording);
        let session = if format == InputFormat::Flv {
            let mut draft = ingest::flv::read_tags(&source, |end, draft| {
                if draft.frames.len().is_multiple_of(128) {
                    observer.checkpoint(IndexPhase::Reading { offset: end, bytes })?;
                }
                let last = draft
                    .frames
                    .last()
                    .filter(|f| {
                        matches!(
                            f.kind,
                            crate::FrameKind::VideoKey
                                | crate::FrameKind::VideoDelta
                                | crate::FrameKind::Audio
                        )
                    })
                    .map(|f| (f.track_id, f.pts_ms));
                if end < bytes
                    && !draft.frames.is_empty()
                    && observer.wants_prefix(end, bytes, draft.frames.len(), last)
                {
                    let prefix =
                        ByteSource::from_bytes(source.display_name(), source.slice_bytes(0..end)?);
                    let session = builder.snapshot_observed(prefix, draft, observer)?;
                    observer.publish(session)?;
                    observer.checkpoint(IndexPhase::Reading { offset: end, bytes })?;
                }
                Ok(())
            })?;
            builder.snapshot_observed(source, &mut draft, observer)?
        } else {
            let draft = ingest::ingest_observed(&source, format, observer)?;
            builder.finish_observed(source, draft, observer)?
        };
        observer.checkpoint(IndexPhase::Preparing)?;
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnalyzerError, ExportRange, FrameId, demo, export_sample_bytes};

    #[derive(Default)]
    struct Inspect {
        snapshots: Vec<AnalysisSession>,
        cancel: bool,
    }
    impl IndexObserver for Inspect {
        fn checkpoint(&mut self, stage: IndexPhase) -> AnalyzerResult<()> {
            if self.cancel && matches!(stage, IndexPhase::Linking { .. }) {
                return Err(AnalyzerError::Cancelled);
            }
            Ok(())
        }
        fn wants_prefix(
            &mut self,
            _: usize,
            _: usize,
            count: usize,
            _: Option<(crate::TrackId, i64)>,
        ) -> bool {
            matches!(count, 5 | 10 | 13)
        }
        fn publish(&mut self, session: AnalysisSession) -> AnalyzerResult<()> {
            self.snapshots.push(session);
            Ok(())
        }
    }

    #[test]
    fn progressive_index_preserves_exact_wire_coverage_and_matches_one_shot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.flv");
        let bytes = demo::build_demo_flv_bytes();
        std::fs::write(&path, &bytes).unwrap();
        let original = AnalysisSession::open_file(&path).unwrap();
        let mut monitor = Inspect::default();
        let all = AnalysisSession::open_observed(&path, &mut monitor).unwrap();
        assert_eq!(monitor.snapshots.len(), 3);
        for (i, s) in monitor.snapshots.iter().enumerate() {
            assert_eq!(s.source_id, all.source_id);
            assert_eq!(s.frames.len(), [5, 10, 13][i]);
            let end = s.frames.last().unwrap().byte_range.end + 4;
            assert_eq!(s.source.len(), end);
            assert_eq!(s.source.as_slice(), &bytes[..end]);
            assert!(s.source.slice_bytes(end..end + 1).is_err());
            assert!(s.frame(FrameId(s.frames.len() as u32)).is_none());
            let from_disk = AnalysisSession::from_bytes("test", bytes.slice(..end), None).unwrap();
            assert_eq!(s.summary, from_disk.summary);
            assert_eq!(s.frames, from_disk.frames);
        }
        assert_eq!(all.frames, original.frames);
        assert_eq!(all.summary, original.summary);
        assert_eq!(all.diagnostics, original.diagnostics);
        let range = ExportRange {
            start_frame: 5,
            end_frame: all.frames.len() - 1,
            snap_to_gop_idr: true,
        };
        assert_eq!(
            export_sample_bytes(&all, range).unwrap(),
            export_sample_bytes(&original, range).unwrap()
        );
    }

    #[test]
    fn cancellation_before_linking_never_publishes_incomplete_records() {
        let dir = tempfile::tempdir().unwrap();
        let mut observer = Inspect {
            cancel: true,
            ..Default::default()
        };
        for (name, bytes) in [
            ("clip.flv", demo::build_demo_flv_bytes().to_vec()),
            ("clip.aac", demo::DEMO_AAC_ADTS.to_vec()),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            assert!(matches!(
                AnalysisSession::open_observed(&path, &mut observer),
                Err(AnalyzerError::Cancelled)
            ));
        }
        assert!(observer.snapshots.is_empty());
    }
}
