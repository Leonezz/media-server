//! The window and subsequent file opens share this lifetime. The worker
//! publishes at most one pending prefix. Cancellation retires its task ID.
use super::*;
use analyzer_runtime::files::{FileProgress, FileRequest};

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
                    errors: batch.errors,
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
                        let progress = job.request.progress();
                        let changed = job.progress != progress;
                        job.progress = progress;
                        if let Some((title, Some(path), session)) = job.request.take_prefix() {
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
