//! A file request owns cancellation and one replaceable prefix. The worker
//! holds no UI entity, and a slow reader cannot queue unbounded snapshots.
use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use analyzer_app::{PreparedSession, TimeTarget};
use analyzer_core::{
    AnalysisSession, AnalyzerError, AnalyzerResult, IndexObserver, IndexPhase, PairSelection,
};

use crate::{FileBatch, OpenTarget, OpenedSession};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileProgress {
    pub file: usize,
    pub bytes: usize,
    pub phase: IndexPhase,
}

#[derive(Default)]
struct State {
    progress: FileProgress,
    prefix: Option<OpenedSession>,
}

pub struct FileRequest {
    state: Mutex<State>,
    cancelled: AtomicBool,
    target: Mutex<Option<TimeTarget>>,
}
impl Default for FileRequest {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            cancelled: AtomicBool::new(false),
            target: Mutex::new(None),
        }
    }
}

impl FileRequest {
    pub fn cancel(&self) {
        let pending = {
            let mut state = self.state.lock().unwrap();
            self.cancelled.store(true, Ordering::Release);
            state.prefix.take()
        };
        // Releasing a large prepared index must not hold the publication lock.
        drop(pending);
    }
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
    /// A prefix and its file size must come from the same observation.
    /// Cancellation and publication both take this lock, so a cancelled
    /// request can never return an unconsumed prefix.
    pub fn poll(&self) -> (FileProgress, Option<OpenedSession>) {
        let mut state = self.state.lock().unwrap();
        (state.progress, state.prefix.take())
    }

    /// Request an extra publication when the sequential FLV reader reaches
    /// this presentation time. It does not move the viewer's selection.
    pub fn request_time(&self, target: Option<TimeTarget>) {
        *self.target.lock().unwrap() = target;
    }

    /// Probe a pair without falling back to opening either file on its own.
    /// The first path is the initialization file and the second is the expected primary.
    pub fn run_pair(
        &self,
        reader: &dyn analyzer_core::RecordingReader,
        first: &Path,
        second: &Path,
    ) -> AnalyzerResult<Option<OpenedSession>> {
        self.try_pair(reader, first, second, &mut PairSelection::Explicit(second))
    }

    fn try_pair(
        &self,
        reader: &dyn analyzer_core::RecordingReader,
        first: &Path,
        second: &Path,
        selection: &mut PairSelection<'_>,
    ) -> AnalyzerResult<Option<OpenedSession>> {
        if self.cancelled() {
            return Err(AnalyzerError::Cancelled);
        }
        let mut observer = Reader {
            job: self,
            file: 0,
            path: first,
            selection: Some(selection),
            single: false,
            published: false,
            last: FileProgress::default(),
        };
        match reader.pair(first, second, &mut observer)? {
            Some((path, session)) => self.prepare(path.to_owned(), session).map(Some),
            None if self.cancelled() => Err(AnalyzerError::Cancelled),
            None => Ok(None),
        }
    }

    fn prepare(&self, path: PathBuf, session: AnalysisSession) -> AnalyzerResult<OpenedSession> {
        if self.cancelled() {
            return Err(AnalyzerError::Cancelled);
        }
        let name = session.name.clone();
        let prepared = PreparedSession::new(session);
        if self.cancelled() {
            return Err(AnalyzerError::Cancelled);
        }
        Ok((name, Some(path), prepared))
    }

    pub fn run(
        &self,
        reader: &dyn analyzer_core::RecordingReader,
        paths: Vec<PathBuf>,
    ) -> FileBatch {
        let mut result = FileBatch::default();
        if let [first, second] = paths.as_slice() {
            // Non-pairs and individually damaged files go through ordinary
            // opening so a failure never hides a healthy second selection.
            let mut selection = PairSelection::Detect;
            match self.try_pair(reader, first, second, &mut selection) {
                Ok(Some(session)) => {
                    result.sessions.push(session);
                    return result;
                }
                Ok(None) => {}
                Err(AnalyzerError::Cancelled) => return result,
                Err(error) if matches!(selection, PairSelection::Recognized) => {
                    result.errors.push((OpenTarget::Pair, error));
                    return result;
                }
                Err(_) => {}
            }
        }
        let single = paths.len() == 1;
        for (file, path) in paths.into_iter().enumerate() {
            if self.cancelled() {
                break;
            }
            let mut observer = Reader {
                job: self,
                file,
                path: &path,
                selection: None,
                single,
                published: false,
                last: FileProgress::default(),
            };
            match reader
                .open(&path, &mut observer)
                .and_then(|session| self.prepare(path, session))
            {
                Ok(session) => result.sessions.push(session),
                Err(AnalyzerError::Cancelled) => break,
                Err(error) => result.errors.push((OpenTarget::File(file), error)),
            }
        }
        result
    }
}

struct Reader<'a> {
    job: &'a FileRequest,
    file: usize,
    path: &'a Path,
    selection: Option<&'a mut dyn IndexObserver>,
    single: bool,
    published: bool,
    last: FileProgress,
}

impl IndexObserver for Reader<'_> {
    fn paired(&mut self, primary: &Path) -> AnalyzerResult<()> {
        if let Some(selection) = &mut self.selection {
            selection.paired(primary)?;
        }
        Ok(())
    }

    fn checkpoint(&mut self, phase: IndexPhase) -> AnalyzerResult<()> {
        if self.job.cancelled() {
            return Err(AnalyzerError::Cancelled);
        }
        if let (IndexPhase::Reading { offset: before, .. }, IndexPhase::Reading { offset, .. }) =
            (self.last.phase, phase)
            && self.last.file == self.file
            && offset.saturating_sub(before) < 64 * 1024
        {
            return Ok(());
        }
        self.last = FileProgress {
            file: self.file,
            bytes: match phase {
                IndexPhase::Reading { bytes, .. } | IndexPhase::Resources { bytes, .. } => bytes,
                _ => self.last.bytes,
            },
            phase,
        };
        self.job.state.lock().unwrap().progress = self.last;
        Ok(())
    }

    fn wants_prefix(
        &mut self,
        end: usize,
        bytes: usize,
        records: usize,
        last: Option<(analyzer_core::TrackId, i64)>,
    ) -> bool {
        if !self.single {
            return false;
        }
        // Small recordings finish before a preview would be useful.
        if !self.published
            && bytes >= 4 * 1024 * 1024
            && end < bytes / 2
            && (records >= 512 || end >= 2 * 1024 * 1024)
        {
            return true;
        }
        if !self.published {
            return false;
        }
        let Some((track, pts)) = last else {
            return false;
        };
        let mut goal = self.job.target.lock().unwrap();
        goal.take_if(|t| t.track == track && pts >= t.pts_ms)
            .is_some()
    }

    fn publish(&mut self, session: AnalysisSession) -> AnalyzerResult<()> {
        self.checkpoint(IndexPhase::Preparing)?;
        let ready = self.job.prepare(self.path.to_owned(), session)?;
        let previous = {
            let mut state = self.job.state.lock().unwrap();
            if self.job.cancelled() {
                return Err(AnalyzerError::Cancelled);
            }
            state.prefix.replace(ready)
        };
        drop(previous);
        self.published = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::WorkspaceEngine;
    use analyzer_core::TrackId;

    #[test]
    fn pair_probe_never_falls_back_and_preserves_cancellation_and_reader_errors() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.flv");
        let second = dir.path().join("second.flv");
        let bytes = analyzer_inputs::demo::build_demo_flv_bytes();
        std::fs::write(&first, &bytes).unwrap();
        std::fs::write(&second, &bytes).unwrap();
        let reader = analyzer_live::Recordings;
        let request = FileRequest::default();
        assert!(
            request
                .run_pair(&reader, &first, &second)
                .unwrap()
                .is_none()
        );
        assert!(request.poll().1.is_none());
        let batch = FileRequest::default().run(&reader, vec![first.clone(), second.clone()]);
        assert_eq!(batch.sessions.len(), 2);
        assert!(batch.errors.is_empty());

        let missing = dir.path().join("absent.mp4");
        assert!(matches!(
            FileRequest::default().run_pair(&reader, &missing, &second),
            Err(AnalyzerError::RecordingIo(_))
        ));
        let cancelled = FileRequest::default();
        cancelled.cancel();
        assert!(matches!(
            cancelled.run_pair(&reader, &missing, &second),
            Err(AnalyzerError::Cancelled)
        ));
    }

    #[test]
    fn a_large_flv_publishes_a_usable_prefix_then_only_the_requested_track() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.flv");
        // Valid FLV audio framing. No decoder participates in the indexer.
        let mut bytes = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
        let mut tag = |ms: u32, data: &[u8]| {
            bytes.push(8);
            bytes.extend_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
            bytes.extend_from_slice(&ms.to_be_bytes()[1..]);
            bytes.extend_from_slice(&[0; 4]);
            bytes.extend_from_slice(data);
            bytes.extend_from_slice(&(11 + data.len() as u32).to_be_bytes());
        };
        tag(0, &[0xaf, 0, 0x11, 0x90]);
        let mut raw = [0; 8192];
        raw[..2].copy_from_slice(&[0xaf, 1]);
        for i in 0..650 {
            tag(i * 21, &raw);
        }
        std::fs::write(&path, &bytes).unwrap();
        let job = FileRequest::default();
        let (initial, prefix) = job.poll();
        assert_eq!(initial, FileProgress::default());
        assert!(prefix.is_none());
        let tab = |sessions| WorkspaceEngine::from_prepared(sessions).0.tabs.remove(0);
        let complete = job.run(&analyzer_live::Recordings, vec![path.clone()]);
        assert!(complete.errors.is_empty(), "{:?}", complete.errors);
        let all = tab(complete.sessions);
        let (progress, prefix) = job.poll();
        let first = tab(vec![prefix.unwrap()]);
        assert_eq!(all.session.frames.len(), 651);
        assert!(first.session.frames.len() < 400);
        assert_eq!(first.session.source_id, all.session.source_id);
        assert_eq!(progress.bytes, bytes.len());
        assert_eq!(progress.phase, IndexPhase::Preparing);
        let target = first.time_target(11_000).unwrap();
        for (track, expected) in [
            (TrackId(999), first.session.frames.len()),
            (target.track, 526),
        ] {
            let job = FileRequest::default();
            job.request_time(Some(TimeTarget { track, ..target }));
            let complete = job.run(&analyzer_live::Recordings, vec![path.clone()]);
            assert!(complete.errors.is_empty());
            let (progress, prefix) = job.poll();
            assert_eq!(progress.bytes, bytes.len());
            let revealed = tab(vec![prefix.unwrap()]);
            assert_eq!(revealed.session.frames.len(), expected);
            assert!(job.poll().1.is_none());
        }
        // Cancel after the worker publishes but before the first UI poll.
        let job = FileRequest::default();
        assert!(
            job.run(&analyzer_live::Recordings, vec![path.clone()])
                .errors
                .is_empty()
        );
        assert!(job.state.lock().unwrap().prefix.is_some());
        job.cancel();
        assert!(job.poll().1.is_none());
        let job = FileRequest::default();
        job.cancel();
        let cancelled = job.run(&analyzer_live::Recordings, vec![path]);
        assert!(cancelled.errors.is_empty() && cancelled.sessions.is_empty());
        assert!(job.poll().1.is_none());
    }
}
