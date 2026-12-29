use std::path::Path;
use yams_diagnostics::ResultExt;

use crate::{
    AnalysisSession, AnalyzerResult, ByteSource, SessionBuilder, SessionOrigin, detect_format,
    ingest,
};

use crate::{IndexObserver, IndexPhase, InputOptions, Inputs};
impl Inputs {
    /// Pair a media-only fragment with exactly one explicitly selected
    /// initialization. Two complete movies retain their ordinary tab behavior.
    /// The returned path is the media file, regardless of selection order.
    pub fn try_open_mp4_pair<'a>(
        first: &'a Path,
        second: &'a Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<Option<(&'a Path, AnalysisSession)>> {
        use mp4_adapter::demux::Mp4File;
        use mp4_formats::fourcc::FourCC;

        enum Part {
            Init,
            Media,
        }
        let classify = |bytes: &ByteSource, path: &Path| -> AnalyzerResult<Option<Part>> {
            if detect_format(bytes.as_slice(), Some(path)) != crate::formats::MP4 {
                return Ok(None);
            }
            let file = Mp4File::scan(bytes.reader()).diagnose(crate::AnalyzerError::Container)?;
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
        let draft = ingest::ingest_observed(&source, crate::formats::MP4, observer)?;
        let session = SessionBuilder::new(crate::formats::MP4, SessionOrigin::Recording)
            .finish_observed(source, draft, observer)?;
        observer.checkpoint(IndexPhase::Preparing)?;
        Ok(Some((path, session)))
    }

    pub fn open_observed(
        path: &Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<AnalysisSession> {
        InputOptions::default().open_observed(path, observer)
    }
}

impl InputOptions {
    pub fn open_observed(
        self,
        path: &Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<AnalysisSession> {
        observer.checkpoint(IndexPhase::Opening)?;
        let source = ByteSource::from_file(path)?;
        let format = detect_format(source.as_slice(), Some(path));
        self.open_source_observed(source, format, observer)
    }

    pub fn open_source_observed(
        self,
        source: ByteSource,
        format: crate::InputFormat,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<AnalysisSession> {
        let bytes = source.len();
        observer.checkpoint(IndexPhase::Reading { offset: 0, bytes })?;
        let mut builder = SessionBuilder::new(format, SessionOrigin::Recording);
        let draft = if self.av2_complete_stream() || self.av2_operating_point().is_some() {
            use ingest::elementary::Av2End;
            if self.vvc_operating_point().is_some() {
                return Err(crate::AnalyzerError::InvalidRange(
                    "An AV2 stream cannot select a VVC operating point".into(),
                ));
            }
            match format {
                crate::formats::AV2_OBU => ingest::elementary::av2_at(&source, observer, self)?,
                crate::formats::IVF => ingest::ivf::read_at(
                    &source,
                    observer,
                    crate::video::Bindings::default(),
                    self,
                )?,
                _ if self.av2_operating_point().is_some() => {
                    return Err(crate::AnalyzerError::UnsupportedFormat(
                        "AV2 operating point requires an AV2 OBU or AV02 IVF recording".into(),
                    ));
                }
                crate::formats::MP4 => {
                    ingest::mp4::ingest_at(&source, observer, Av2End::Bitstream)?
                }
                _ => {
                    return Err(crate::AnalyzerError::UnsupportedFormat(
                        "Complete AV2 requires AV2 OBU, AV02 IVF or a self-contained AV2 MP4"
                            .into(),
                    ));
                }
            }
        } else if let Some(point) = self.vvc_operating_point() {
            if format != crate::formats::VVC_ANNEX_B {
                return Err(crate::AnalyzerError::UnsupportedFormat(
                    "VVC operating point requires an Annex B VVC recording".into(),
                ));
            }
            ingest::elementary::vvc_at(&source, observer, Some(point))?
        } else {
            crate::detect::readers().read(
                format,
                &source,
                observer,
                &mut |end, draft, observer| {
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
                        let prefix = ByteSource::from_bytes(
                            source.display_name(),
                            source.slice_bytes(0..end)?,
                        );
                        let session = builder.snapshot_observed(prefix, draft, observer)?;
                        observer.publish(session)?;
                        observer.checkpoint(IndexPhase::Reading { offset: end, bytes })?;
                    }
                    Ok(())
                },
            )?
        };
        let session = builder.finish_observed(source, draft, observer)?;
        observer.checkpoint(IndexPhase::Preparing)?;
        Ok(session)
    }
}

impl analyzer_core::RecordingReader for InputOptions {
    fn open(
        &self,
        path: &Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<AnalysisSession> {
        self.open_observed(path, observer)
    }

    fn pair<'a>(
        &self,
        first: &'a Path,
        second: &'a Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<Option<(&'a Path, AnalysisSession)>> {
        if *self != Self::default() {
            return Ok(None);
        }
        Inputs::try_open_mp4_pair(first, second, observer)
    }
}

impl analyzer_core::RecordingReader for Inputs {
    fn open(
        &self,
        path: &Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<AnalysisSession> {
        Self::open_observed(path, observer)
    }
    fn pair<'a>(
        &self,
        first: &'a Path,
        second: &'a Path,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<Option<(&'a Path, AnalysisSession)>> {
        Self::try_open_mp4_pair(first, second, observer)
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
        let original = crate::Inputs::open_file(&path).unwrap();
        let mut monitor = Inspect::default();
        let all = crate::Inputs::open_observed(&path, &mut monitor).unwrap();
        assert_eq!(monitor.snapshots.len(), 3);
        for (i, s) in monitor.snapshots.iter().enumerate() {
            assert_eq!(s.source_id, all.source_id);
            assert_eq!(s.frames.len(), [5, 10, 13][i]);
            let end = s.frames.last().unwrap().byte_range.end + 4;
            assert_eq!(s.source.len(), end);
            assert_eq!(s.source.as_slice(), &bytes[..end]);
            assert!(s.source.slice_bytes(end..end + 1).is_err());
            assert!(s.frame(FrameId(s.frames.len() as u32)).is_none());
            let from_disk = crate::Inputs::from_bytes("test", bytes.slice(..end), None).unwrap();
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
    fn progressive_flv_only_reports_back_pointers_in_each_published_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("damaged.flv");
        let mut bytes = demo::build_demo_flv_bytes().to_vec();
        let clean = Inputs::from_bytes("original.flv", bytes.clone().into(), None).unwrap();
        let middle = clean.packets[6].byte_range.end;
        for start in [9, middle] {
            bytes[start..start + 4].copy_from_slice(&1u32.to_be_bytes());
        }
        bytes.pop();
        std::fs::write(&path, bytes).unwrap();
        let mut monitor = Inspect::default();
        let final_view = Inputs::open_observed(&path, &mut monitor).unwrap();
        assert_eq!(final_view.frames, clean.frames);
        assert_eq!(final_view.packets, clean.packets);
        assert!(!monitor.snapshots.is_empty());
        let mut previous = Vec::new();
        for view in monitor.snapshots.iter().chain([&final_view]) {
            let entries: Vec<_> = view
                .diagnostics
                .iter()
                .filter_map(|d| match d.evidence {
                    Some(crate::DiagnosticEvidence::Container { start, end, .. }) => {
                        assert!(end <= view.source.len());
                        Some((d.id, start))
                    }
                    _ => None,
                })
                .collect();
            assert!(entries.starts_with(&previous));
            assert_eq!(
                entries.len(),
                1 + usize::from(view.source.len() > middle)
                    + usize::from(view.source.len() == final_view.source.len())
            );
            previous = entries;
        }
        assert_eq!(
            previous
                .into_iter()
                .map(|(_, start)| start)
                .collect::<Vec<_>>(),
            [9, middle, final_view.source.len() - 3]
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
                crate::Inputs::open_observed(&path, &mut observer),
                Err(AnalyzerError::Cancelled)
            ));
        }
        assert!(observer.snapshots.is_empty());
    }
}
