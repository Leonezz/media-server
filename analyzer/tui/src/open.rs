//! One cancellable file job. The event loop is the only owner of the join
//! handle and the only thread that submits events to the workspace.
use std::{
    io,
    path::PathBuf,
    sync::Arc,
    thread::{self, JoinHandle},
};

use analyzer_app::{AppEvent, TaskId, TimeTarget};
use analyzer_core::{AnalyzerError, AnalyzerResult, IndexPhase};
use analyzer_live::Recordings;
use analyzer_runtime::{
    OpenedSession,
    files::{FileProgress, FileRequest},
};

use crate::Error;

pub(crate) struct Opening {
    task_id: TaskId,
    request: Arc<FileRequest>,
    progress: FileProgress,
    worker: Option<JoinHandle<AnalyzerResult<OpenedSession>>>,
}

impl Opening {
    pub(crate) fn start(
        task_id: TaskId,
        paths: Vec<PathBuf>,
        options: analyzer_inputs::InputOptions,
    ) -> io::Result<Self> {
        if !matches!(paths.len(), 1 | 2) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected one recording or an initialization and media pair",
            ));
        }
        let request = Arc::new(FileRequest::default());
        let job = Arc::clone(&request);
        let worker = thread::Builder::new()
            .name("analyzer-open".into())
            .spawn(move || {
                let reader = Recordings::with_options(&options);
                if let [init, media] = paths.as_slice() {
                    // Explicit --init gives the paths roles. A reversed pair must fail
                    // even though a desktop multi-selection accepts either order.
                    return job
                        .run_pair(reader, init, media)?
                        .ok_or_else(analyzer_core::PairSelection::invalid);
                }
                let mut batch = job.run(reader, paths);
                if let Some((_, error)) = batch.errors.pop() {
                    return Err(error);
                }
                batch.sessions.pop().ok_or(AnalyzerError::Cancelled)
            })?;
        Ok(Self {
            task_id,
            request,
            progress: FileProgress::default(),
            worker: Some(worker),
        })
    }

    pub(crate) fn task_id(&self) -> TaskId {
        self.task_id
    }

    pub(crate) fn request_time(&self, target: Option<TimeTarget>) {
        self.request.request_time(target);
    }

    pub(crate) fn progress(&self) -> String {
        match self.progress.phase {
            IndexPhase::Opening => "Opening recording".into(),
            IndexPhase::Reading { offset, bytes } => format!("Reading {offset}/{bytes} bytes"),
            IndexPhase::Resources { bytes, packets } => {
                format!("Reading playlist · {bytes} bytes · {packets} packets")
            }
            IndexPhase::Packets { processed, count } => {
                format!("Indexing packets {processed}/{count}")
            }
            IndexPhase::Linking { processed, count } => {
                format!("Linking records {processed}/{count}")
            }
            IndexPhase::Diagnostics => "Checking recording".into(),
            IndexPhase::Preparing => "Preparing workspace".into(),
        }
    }

    pub(crate) fn poll(&mut self) -> Result<Option<AppEvent>, Error> {
        // Sample completion first. A prefix published concurrently with this poll
        // will then be observed before the final session on the next tick.
        let finished = self.worker.as_ref().is_some_and(JoinHandle::is_finished);
        let (progress, prefix) = self.request.poll();
        self.progress = progress;
        if let Some((title, Some(path), session)) = prefix {
            return Ok(Some(AppEvent::FilePrefix {
                task_id: self.task_id,
                title,
                path,
                total_bytes: progress.bytes,
                session,
            }));
        }
        if finished && let Some(worker) = self.worker.take() {
            let session = worker.join().map_err(|_| Error::Worker)??;
            return Ok(Some(AppEvent::FilesOpened {
                task_id: self.task_id,
                sessions: vec![session],
                errors: Vec::new(),
            }));
        }
        Ok(None)
    }

    pub(crate) fn close(&mut self) -> Result<(), Error> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        self.request.cancel();
        match worker.join().map_err(|_| Error::Worker)? {
            Ok(_) | Err(AnalyzerError::Cancelled) => Ok(()),
            Err(error) => Err(Error::Analyze(error)),
        }
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            tracing::error!(task_id = self.task_id.0, %error, "could not close recording worker");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn next_event(opening: &mut Opening) -> Result<AppEvent, Error> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(event) = opening.poll()? {
                return Ok(event);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for file event"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn single_recording_completes_once_without_showing_its_path_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PRIVATE.flv");
        std::fs::write(&path, analyzer_inputs::demo::build_demo_flv_bytes()).unwrap();
        let mut opening =
            Opening::start(TaskId(7), vec![path.clone()], Default::default()).unwrap();
        assert_eq!(opening.task_id(), TaskId(7));
        assert!(!opening.progress().contains("PRIVATE"));
        let AppEvent::FilesOpened {
            task_id,
            sessions,
            errors,
        } = next_event(&mut opening).unwrap()
        else {
            panic!("small recording should finish without a prefix");
        };
        assert_eq!(task_id, TaskId(7));
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].1.as_ref(), Some(&path));
        assert!(errors.is_empty());
        assert!(!opening.progress().contains("PRIVATE"));
        assert!(opening.poll().unwrap().is_none());
        opening.close().unwrap();
    }

    #[test]
    fn queued_prefix_precedes_completion_even_for_a_slow_consumer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.flv");
        let mut bytes = analyzer_inputs::demo::build_demo_flv_bytes().to_vec();
        // Six complete 1 MiB audio tags cross the prefix threshold with just a
        // handful of records. The indexer does not decode their payload.
        for ms in 300_u32..306 {
            bytes.extend_from_slice(&[8, 0x10, 0, 0]);
            bytes.extend_from_slice(&ms.to_be_bytes()[1..]);
            bytes.extend_from_slice(&[0, 0, 0, 0, 0xaf, 1]);
            bytes.resize(bytes.len() + (1 << 20) - 2, 0);
            bytes.extend_from_slice(&((1_u32 << 20) + 11).to_be_bytes());
        }
        std::fs::write(&path, &bytes).unwrap();
        let mut opening =
            Opening::start(TaskId(12), vec![path.clone()], Default::default()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !opening.worker.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < deadline, "worker did not finish");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(
            opening.poll().unwrap(),
            Some(AppEvent::FilePrefix { task_id: TaskId(12), path: p, total_bytes, .. })
                if p == path && total_bytes == bytes.len()
        ));
        assert!(matches!(
            opening.poll().unwrap(),
            Some(AppEvent::FilesOpened {
                task_id: TaskId(12),
                ..
            })
        ));
        assert!(opening.poll().unwrap().is_none());
    }

    #[test]
    fn explicit_init_rejects_two_files_that_would_open_independently() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.flv");
        let second = dir.path().join("second.flv");
        let bytes = analyzer_inputs::demo::build_demo_flv_bytes();
        std::fs::write(&first, &bytes).unwrap();
        std::fs::write(&second, &bytes).unwrap();
        let mut opening =
            Opening::start(TaskId(8), vec![first, second], Default::default()).unwrap();
        assert!(matches!(
            next_event(&mut opening),
            Err(Error::Analyze(AnalyzerError::InvalidRange(_)))
        ));
        assert!(opening.poll().unwrap().is_none());
        opening.close().unwrap();
    }

    #[test]
    fn explicit_init_checks_roles_before_the_operating_point() {
        use analyzer_inputs::{
            InputOptions,
            demo::{Av2SampleEntryKind, build_av2_mp4},
        };
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.mp4");
        let media = dir.path().join("media.m4s");
        let data = build_av2_mp4(Av2SampleEntryKind::Au02, true);
        let split = data.windows(4).position(|w| w == b"moof").unwrap() - 4;
        std::fs::write(&init, &data[..split]).unwrap();
        std::fs::write(&media, &data[split..]).unwrap();
        let options = InputOptions::default()
            .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap());
        let mut reversed =
            Opening::start(TaskId(8), vec![media.clone(), init.clone()], options).unwrap();
        assert!(matches!(
            next_event(&mut reversed),
            Err(Error::Analyze(AnalyzerError::InvalidRange(_)))
        ));
        let mut correct = Opening::start(TaskId(9), vec![init, media], options).unwrap();
        assert!(matches!(
            next_event(&mut correct),
            Err(Error::Analyze(error @ AnalyzerError::InvalidRecord(_)))
                if error.public_message().contains("av2.missing_operating_point")
        ));
    }

    #[test]
    fn cancellation_joins_the_worker_and_suppresses_late_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.flv");
        std::fs::write(&path, analyzer_inputs::demo::build_demo_flv_bytes()).unwrap();
        let mut opening = Opening::start(TaskId(9), vec![path], Default::default()).unwrap();
        opening.close().unwrap();
        assert!(opening.request.cancelled());
        assert!(opening.worker.is_none());
        assert_eq!(Arc::strong_count(&opening.request), 1);
        assert!(opening.poll().unwrap().is_none());
        opening.close().unwrap();
    }

    #[test]
    fn worker_panic_is_observed_exactly_once() {
        let mut opening = Opening {
            task_id: TaskId(10),
            request: Arc::default(),
            progress: FileProgress::default(),
            worker: Some(thread::spawn(|| std::panic::resume_unwind(Box::new(())))),
        };
        assert!(matches!(next_event(&mut opening), Err(Error::Worker)));
        assert!(opening.poll().unwrap().is_none());
        opening.close().unwrap();
    }
}
