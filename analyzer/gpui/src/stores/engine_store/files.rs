//! The window and subsequent file opens share this lifetime. The worker
//! publishes at most one pending prefix. Cancellation retires its task ID.
use super::*;
use analyzer_runtime::{
    OpenTarget,
    files::{FileProgress, FileRequest},
};
use rust_i18n::t;
use yams_diagnostics::DiagnosticReport;

// Keep stable diagnostic identifiers next to the localized explanation.
pub(super) fn file_failure(
    error: &analyzer_core::AnalyzerError,
    subject: impl Fn(&str) -> String,
) -> Notice {
    let report =
        DiagnosticReport::capture(error).with_fallback(error.diagnostic_or("analyzer.failed"));
    Notice::new(|language| {
        format!(
            "{} · {} ({report})",
            subject(language),
            analyzer_app::messages::analyzer_error(error, language)
        )
    })
}

fn open_failure(
    task_id: TaskId,
    target: OpenTarget,
    error: analyzer_core::AnalyzerError,
) -> Notice {
    let (kind, file) = match target {
        OpenTarget::File(index) => ("file", Some(index + 1)),
        OpenTarget::Pair => ("mp4_pair", None),
        OpenTarget::Example => ("example", None),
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
    file_failure(&error, |language| match target {
        OpenTarget::File(index) => {
            t!("file_number", locale = language, number = index + 1).into_owned()
        }
        OpenTarget::Pair => t!("mp4_pair_failed", locale = language).into_owned(),
        OpenTarget::Example => t!("example_file", locale = language).into_owned(),
    })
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
                analyzer_runtime::open_example(analyzer_decode::demo::example())
            } else {
                request.run(&analyzer_live::Recordings, paths)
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
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let dir = tempfile::tempdir().unwrap();
    let batch = FileRequest::default().run(
        &analyzer_live::Recordings,
        vec![dir.path().join("PRIVATE.flv")],
    );
    let (target, error) = batch.errors.into_iter().next().unwrap();
    let message = open_failure(TaskId(23), target, error);
    for (language, prefix) in [("en", "File 1"), ("zh-CN", "第 1 个文件")] {
        let text = message.text(language);
        assert!(text.starts_with(prefix) && text.contains("io.not_found"));
        assert!(!text.contains("PRIVATE"));
    }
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
    assert!(!observed.contains("PRIVATE"));
}
