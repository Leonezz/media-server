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
    /// A local playlist has no trustworthy total before resolving its children.
    Resources {
        bytes: usize,
        packets: usize,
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
    /// Pair a media-only fragment with exactly one explicitly selected
    /// initialization. Two complete movies retain their ordinary tab behavior.
    /// The returned path is the media file, regardless of selection order.
    pub fn try_open_mp4_pair<'a>(
        first: &'a Path,
        second: &'a Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<Option<(&'a Path, Self)>> {
        use mp4_adapter::demux::Mp4File;
        use mp4_formats::fourcc::FourCC;

        enum Part {
            Init,
            Media,
        }
        let classify = |bytes: &ByteSource, path: &Path| -> AnalyzerResult<Option<Part>> {
            if detect_format(bytes.as_slice(), Some(path)) != InputFormat::Mp4 {
                return Ok(None);
            }
            let file = Mp4File::scan(bytes.reader())?;
            let has = |kind| file.boxes().iter().any(|b| b.box_type == kind);
            Ok(
                match (has(FourCC::MOOV), has(FourCC::MOOF), has(FourCC::MDAT)) {
                    (true, false, false) => Some(Part::Init),
                    (false, true, true) => Some(Part::Media),
                    _ => None,
                },
            )
        };
        observer.checkpoint(IndexPhase::Opening)?;
        let a = ByteSource::from_file(first)?;
        let Some(part) = classify(&a, first)? else {
            return Ok(None);
        };
        let b = ByteSource::from_file(second)?;
        let (init, media, init_path, path) = match (part, classify(&b, second)?) {
            (Part::Init, Some(Part::Media)) => (a, b, first, second),
            (Part::Media, Some(Part::Init)) => (b, a, second, first),
            _ => return Ok(None),
        };
        let bytes = init.len().checked_add(media.len()).ok_or_else(|| {
            crate::AnalyzerError::InvalidRange("combined MP4 input too large".into())
        })?;
        observer.checkpoint(IndexPhase::Reading { offset: 0, bytes })?;
        let source = ByteSource::from_chunks(
            format!("{} + {}", init.display_name(), media.display_name()),
            vec![
                init.slice_bytes(0..init.len())?,
                media.slice_bytes(0..media.len())?,
            ],
        )
        .with_file_ranges([
            (init_path.to_owned(), 0..init.len() as u64),
            (path.to_owned(), 0..media.len() as u64),
        ])?;
        let draft = ingest::ingest_observed(&source, InputFormat::Mp4, observer)?;
        let session = SessionBuilder::new(InputFormat::Mp4, SessionOrigin::Recording)
            .finish_observed(source, draft, observer)?;
        observer.checkpoint(IndexPhase::Preparing)?;
        Ok(Some((path, session)))
    }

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
