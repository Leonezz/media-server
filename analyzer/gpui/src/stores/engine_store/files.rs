//! The window and subsequent file opens share this lifetime. The worker
//! publishes at most one pending prefix. Cancellation retires its task ID.
use super::*;
use analyzer_runtime::{
    OpenTarget,
    files::{FileProgress, FileRequest},
};

fn open_failure(
    task_id: TaskId,
    target: OpenTarget,
    error: analyzer_core::AnalyzerError,
) -> String {
    let (kind, file, subject) = match target {
        OpenTarget::File(index) => (
            "file",
            Some(index + 1),
            TEXT.file_number
                .replace("{number}", &(index + 1).to_string()),
        ),
        OpenTarget::Mp4Pair => ("mp4_pair", None, TEXT.mp4_pair_failed.to_owned()),
        OpenTarget::Example => ("example", None, TEXT.example_file.to_owned()),
    };
    log_failure!(
        WARN,
        "analyzer.open",
        &error,
        error.diagnostic_or("analyzer.open"),
        "Could not open recording",
        task_id = task_id.0,
        input = kind,
        file = file
    );
    format!("{subject} · {}", error.public_message())
}

pub(crate) struct Opening {
    pub(crate) request: Arc<FileRequest>,
    pub(crate) progress: FileProgress,
}

impl EngineStore {
    pub(super) fn open_files(
        &mut self,
        task_id: TaskId,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let request = Arc::new(FileRequest::default());
        self.files.insert(
            task_id,
            Opening {
                request: request.clone(),
                progress: FileProgress::default(),
            },
        );
        // Start I/O while GPUI is preparing the first window frame.
        let worker = cx.background_executor().spawn(async move {
            if paths.is_empty() {
                analyzer_runtime::open_example()
            } else {
                request.run(paths)
            }
        });
        cx.spawn(async move |this, cx| {
            let batch = worker.await;
            let _ = this.update(cx, |store, cx| {
                let Some(_) = store.files.remove(&task_id) else {
                    return;
                };
                let effects = store.engine.apply_event(AppEvent::FilesOpened {
                    task_id,
                    sessions: batch.sessions,
                    errors: batch
                        .errors
                        .into_iter()
                        .map(|(target, error)| open_failure(task_id, target, error))
                        .collect(),
                });
                store.run_effects(effects, None, cx);
                cx.notify();
            });
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                let running = this
                    .update(cx, |store, cx| {
                        let Some(job) = store.files.get_mut(&task_id) else {
                            return false;
                        };
                        let (progress, prefix) = job.request.poll();
                        let changed = job.progress != progress;
                        job.progress = progress;
                        if let Some((title, Some(path), session)) = prefix {
                            let effects = store.engine.apply_event(AppEvent::FilePrefix {
                                task_id,
                                title,
                                path,
                                total_bytes: progress.bytes,
                                session,
                            });
                            store.run_effects(effects, None, cx);
                            cx.notify();
                        } else if changed {
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !running {
                    break;
                }
                // A first prefix may already be waiting after window creation.
                // Throttle later progress updates, not that initial handoff.
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
            }
        })
        .detach();
    }
}

#[test]
fn failed_file_opens_report_the_selection_once_without_paths() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let dir = tempfile::tempdir().unwrap();
    let batch = FileRequest::default().run(vec![dir.path().join("PRIVATE.flv")]);
    let (target, error) = batch.errors.into_iter().next().unwrap();
    let message = open_failure(TaskId(23), target, error);
    assert!(
        message.contains(&TEXT.file_number.replace("{number}", "1"))
            && message.contains("io.not_found")
    );
    let observed = logs.contents();
    assert_eq!(observed.lines().count(), 1);
    for field in [
        "analyzer.open",
        "recording.open",
        "io.not_found",
        "task_id=23",
        "file=1",
    ] {
        assert!(observed.contains(field), "{observed}");
    }
    assert!(!message.contains("PRIVATE") && !observed.contains("PRIVATE"));
}
