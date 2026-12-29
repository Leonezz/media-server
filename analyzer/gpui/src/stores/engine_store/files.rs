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

fn recording_title(
    mut title: String,
    options: analyzer_inputs::InputOptions,
    language: &str,
) -> String {
    if let Some(point) = options.vvc_operating_point() {
        return format!(
            "{title} · OLS {} / HTID {}",
            point.ols_index(),
            point.highest_tid()
        );
    }
    if let Some(point) = options.av2_operating_point() {
        title = format!("{title} · AV2 OPS {point}");
    }
    if options.av2_complete_stream() {
        title = format!("{title} · {}", t!("av2_complete_stream", locale = language));
    }
    title
}

fn open_failure(
    task_id: TaskId,
    target: OpenTarget,
    error: analyzer_core::AnalyzerError,
    options: analyzer_inputs::InputOptions,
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
    let subject = |language: &str| match target {
        OpenTarget::File(index) => {
            let file = t!("file_number", locale = language, number = index + 1);
            recording_title(file.into_owned(), options, language)
        }
        OpenTarget::Pair => t!("mp4_pair_failed", locale = language).into_owned(),
        OpenTarget::Example => t!("example_file", locale = language).into_owned(),
    };
    if options != analyzer_inputs::InputOptions::default()
        && matches!(error, analyzer_core::AnalyzerError::UnsupportedFormat(_))
    {
        let report = DiagnosticReport::capture(&error);
        return Notice::new(|language| {
            format!(
                "{} · {} ({report})",
                subject(language),
                if options.av2_operating_point().is_some() {
                    t!("failure_av2_operating_point_format", locale = language)
                } else if options.av2_complete_stream() {
                    t!("failure_av2_complete_stream_format", locale = language)
                } else {
                    t!("failure_vvc_operating_point_format", locale = language)
                }
            )
        });
    }
    file_failure(&error, subject)
}

pub(crate) struct Opening {
    pub(crate) request: Arc<FileRequest>,
    pub(crate) progress: FileProgress,
}

fn load_recordings(
    request: &FileRequest,
    paths: Vec<PathBuf>,
    options: analyzer_inputs::InputOptions,
) -> analyzer_runtime::FileBatch {
    let mut batch = request.run(analyzer_live::Recordings::with_options(&options), paths);
    if options != analyzer_inputs::InputOptions::default() {
        for (title, _, _) in &mut batch.sessions {
            *title = recording_title(std::mem::take(title), options, &rust_i18n::locale());
        }
    }
    batch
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
        let options = self.file_options;
        let worker = cx.background_executor().spawn(async move {
            if paths.is_empty() {
                analyzer_runtime::open_example(analyzer_decode::demo::example())
            } else {
                load_recordings(&request, paths, options)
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
                        .map(|(target, error)| open_failure(task_id, target, error, options))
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
fn av2_launch_preserves_the_explicit_end_and_rejects_other_inputs() {
    let parse = |args: &[&str]| crate::Launch::parse(args.iter().map(std::ffi::OsString::from));
    let file = "../../codec/av2/tests/data/avm-order-resize.obu";
    let other = "../../codec/vvc/tests/vtm-ols.vvc";
    let flag = "--av2-complete-stream";
    for args in [
        &[flag][..],
        &[flag, flag, file],
        &[file, flag, "--vvc-operating-point=0:0"],
        &["--vvc-operating-point", "0:0", flag, other],
    ] {
        assert!(parse(args).is_err());
    }
    assert_eq!(parse(&["--", flag]).unwrap().paths, [PathBuf::from(flag)]);
    let launch = parse(&[file, flag, "--", other]).unwrap();
    let mut batch = load_recordings(&FileRequest::default(), launch.paths, launch.options);
    assert_eq!(batch.sessions.len(), 1);
    let store = EngineStore::new(batch.sessions);
    let tab = store.active_tab();
    assert!(tab.title.contains("AV2"));
    assert_eq!(tab.session.presentation().displays().len(), 4);
    assert_eq!(batch.errors.len(), 1);
    let (target, error) = batch.errors.pop().unwrap();
    assert!(matches!(target, OpenTarget::File(1)));
    let message = open_failure(TaskId(9), target, error, launch.options);
    for locale in ["en", "zh-CN"] {
        let text = message.text(locale);
        assert!(
            text.contains("AV02 IVF") && text.contains("AV2 MP4"),
            "{text}"
        );
        assert!(!text.contains(other));
    }
}

#[test]
fn paired_av2_launch_reports_the_stream_error_once_in_either_order() {
    use analyzer_inputs::demo::{Av2SampleEntryKind, build_av2_mp4};
    let dir = tempfile::tempdir().unwrap();
    let init = dir.path().join("private-init.mp4");
    let fragment = dir.path().join("private-fragment.m4s");
    let bytes = build_av2_mp4(Av2SampleEntryKind::Av02, true);
    let split = bytes.windows(4).position(|w| w == b"moof").unwrap() - 4;
    std::fs::write(&init, &bytes[..split]).unwrap();
    std::fs::write(&fragment, &bytes[split..]).unwrap();
    let launch = crate::Launch::parse(
        ["--av2-operating-point", "0:0:0", "file"]
            .into_iter()
            .map(std::ffi::OsString::from),
    )
    .unwrap();
    for paths in [[&init, &fragment], [&fragment, &init]] {
        let batch = load_recordings(
            &FileRequest::default(),
            Vec::from(paths.map(Clone::clone)),
            launch.options,
        );
        assert!(batch.sessions.is_empty());
        assert!(
            matches!(
                batch.errors.as_slice(),
                [(OpenTarget::Pair, error @ analyzer_core::AnalyzerError::InvalidRecord(_))]
                    if error.public_message().contains("av2.missing_operating_point")
            ),
            "{:?}",
            batch.errors
        );
    }
}

#[test]
fn vvc_launch_files_apply_the_requested_point_and_keep_failures_explicit() {
    let parse = |args: &[&str]| crate::Launch::parse(args.iter().map(std::ffi::OsString::from));
    let file = "../../codec/vvc/tests/vtm-ols.vvc";
    let other = "../inputs/tests/svt-av2.ivf";
    for argv in [
        &["--vvc-operating-point", "1:0", file, other][..],
        &[file, "--vvc-operating-point=1:0", "--", other],
    ] {
        let launch = parse(argv).unwrap();
        let mut batch = load_recordings(&FileRequest::default(), launch.paths, launch.options);
        assert_eq!(batch.sessions.len(), 1);
        assert_eq!(batch.errors.len(), 1);
        let (target, error) = batch.errors.pop().unwrap();
        assert!(matches!(target, OpenTarget::File(1)));
        assert!(matches!(
            error,
            analyzer_core::AnalyzerError::UnsupportedFormat(_)
        ));
        let message = open_failure(TaskId(9), target, error, launch.options);
        for locale in ["en", "zh-CN"] {
            let text = message.text(locale);
            assert!(
                text.contains("OLS 1 / HTID 0") && text.contains("Annex B VVC"),
                "{text}"
            );
            assert!(!text.contains(other));
        }
        let store = EngineStore::new(batch.sessions);
        let tab = store.active_tab();
        assert!(tab.title.contains("OLS 1 / HTID 0"));
        assert_eq!(
            tab.session.presentation().pictures()[0]
                .layer
                .unwrap()
                .spatial,
            3
        );
    }
    for argv in [
        &["--vvc-operating-point"][..],
        &["--vvc-operating-point", "0:0"],
        &["--vvc-operating-point", "0:7", file],
        &[
            "--vvc-operating-point=0:0",
            "--vvc-operating-point=1:0",
            file,
        ],
    ] {
        assert!(parse(argv).is_err());
    }
    let escaped = parse(&["--", "--vvc-operating-point"]).unwrap();
    assert_eq!(escaped.paths, [PathBuf::from("--vvc-operating-point")]);
    assert_eq!(escaped.options, Default::default());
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
    let message = open_failure(TaskId(23), target, error, Default::default());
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
