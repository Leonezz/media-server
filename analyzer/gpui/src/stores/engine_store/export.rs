//! The native chooser and retries keep the exact confirmed snapshot. Recheck
//! every open path for every attempt, including files opened after a failure.
use analyzer_core::{AnalysisSession, export::ExportTarget};
use rust_i18n::t;

use super::*;
use crate::layout::export_dialog;

pub(super) struct SaveRequest {
    session: Arc<AnalysisSession>,
    export: Export,
}

fn clip_name(session: &AnalysisSession, request: analyzer_core::ExportRequest) -> Option<String> {
    let format = match request.target {
        ExportTarget::Av2AnnexB(_) => analyzer_inputs::formats::AV2_OBU,
        ExportTarget::Source | ExportTarget::Mp4(_) => session.format,
    };
    Some(format!(
        "slice_{}_{}.{}",
        request.range.start_frame, request.range.end_frame, format.profile.extension?
    ))
}

impl EngineStore {
    pub(super) fn prompt_clip(
        &mut self,
        task_id: TaskId,
        sid: SessionId,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.engine.tab_by_id(sid) else {
            return;
        };
        if !export_dialog::available(tab) {
            self.finish_export(
                task_id,
                Notice::new(|locale| t!("save_report_only", locale = locale)),
                true,
                None,
                cx,
            );
            return;
        }
        let Some(window) = window else {
            self.finish_export(
                task_id,
                Notice::new(|locale| t!("save_no_window", locale = locale)),
                true,
                None,
                cx,
            );
            return;
        };
        // Preview and save the same snapshot even if a live capture appends frames
        // or another tab finishes loading while the dialog is open.
        let session = tab.session.clone();
        let store = cx.weak_entity();
        export_dialog::open(tab, window, cx, move |result, cx| {
            let _ = store.update(cx, |store, cx| {
                if let Some(range) = result {
                    store.prompt_export(task_id, sid, session, Export::Slice(range), cx);
                } else {
                    store.finish_export(
                        task_id,
                        Notice::new(|locale| t!("export_cancelled", locale = locale)),
                        false,
                        None,
                        cx,
                    );
                }
            });
        });
    }

    pub(in crate::stores) fn export_audio(
        &mut self,
        context: Arc<analyzer_playback::AudioContext>,
        samples: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) {
        let task_id = self.engine.begin_export();
        let tab = self.active_tab();
        self.prompt_export(
            task_id,
            tab.id,
            tab.session.clone(),
            Export::Audio { context, samples },
            cx,
        );
    }

    pub(super) fn prompt_export(
        &mut self,
        task_id: TaskId,
        sid: SessionId,
        session: Arc<AnalysisSession>,
        export: Export,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.engine.tab_by_id(sid) else {
            return;
        };
        if self.engine.pending_export_session(task_id) != Some(sid) {
            return;
        }
        let suggested = match &export {
            Export::Slice(range) => {
                let Some(name) = clip_name(&session, *range) else {
                    self.finish_export(
                        task_id,
                        Notice::new(|locale| t!("save_unsupported", locale = locale)),
                        true,
                        None,
                        cx,
                    );
                    return;
                };
                name
            }
            Export::Report => format!("{}_doctor.md", tab.title.replace([' ', '/', ':'], "_")),
            Export::Dependencies(graph) => {
                let (x, y) = graph.locked_visible_luma;
                format!(
                    "dependencies_{}_{:?}_{x}_{y}.json",
                    graph.nodes[0].address.frame.0, graph.component
                )
            }
            Export::Audio { context, samples } => {
                let millis = |n: usize| {
                    (context.start_us as f64 / 1000.
                        + n as f64 * 1000. / f64::from(context.pcm.sample_rate))
                    .round() as i64
                };
                format!(
                    "audio_{}-{}ms.wav",
                    millis(samples.start),
                    millis(samples.end)
                )
            }
        };
        let default_dir = tab
            .source_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        if let Some(cache) = self.caches.get_mut(&sid) {
            cache.retry = None;
        }
        let request = SaveRequest { session, export };
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let path = rx.await;
            let Ok(Some(open_recordings)) = this.update(cx, |store, _| {
                store.engine.pending_export_session(task_id)?;
                store.active_exports += 1;
                Some(store.engine.protected_recordings())
            }) else {
                return;
            };
            let (message, retry) = match path {
                Ok(Ok(Some(path))) => {
                    cx.background_executor()
                        .spawn(async move {
                            match request
                                .export
                                .write(&request.session, &path, &open_recordings)
                            {
                                Ok(()) => (
                                    Notice::new(|language| {
                                        t!("save_done", locale = language, path = path.display())
                                    }),
                                    None,
                                ),
                                Err(err) => {
                                    log_failure!(
                                        WARN,
                                        "analyzer.export",
                                        &err,
                                        err.diagnostic_or("export.failed"),
                                        "Export failed",
                                        task_id = task_id.0,
                                        session_id = sid.0
                                    );
                                    (
                                        files::file_failure(&err, |language| {
                                            t!("export_failed", locale = language).into_owned()
                                        }),
                                        Some(request),
                                    )
                                }
                            }
                        })
                        .await
                }
                Ok(Ok(None)) => (
                    Notice::new(|locale| t!("export_cancelled", locale = locale)),
                    None,
                ),
                Ok(Err(error)) => {
                    log_failure!(
                        WARN,
                        "analyzer.save_dialog",
                        error.as_ref(),
                        reason!("dialog.save"),
                        "Could not show the save dialog",
                        task_id = task_id.0,
                        session_id = sid.0
                    );
                    (
                        Notice::new(|locale| t!("save_failed", locale = locale)),
                        Some(request),
                    )
                }
                Err(_) => {
                    tracing::warn!(
                        operation = "analyzer.save_dialog",
                        code = "dialog.closed",
                        task_id = task_id.0,
                        session_id = sid.0,
                        "Save dialog closed without a result"
                    );
                    (
                        Notice::new(|locale| t!("save_closed", locale = locale)),
                        Some(request),
                    )
                }
            };
            let _ = this.update(cx, |store, cx| {
                store.active_exports -= 1;
                let failed = retry.is_some();
                store.finish_export(task_id, message, failed, retry, cx);
                cx.emit(ExportFinished { failed });
            });
        })
        .detach();
    }

    pub(crate) fn can_retry_save(&self) -> bool {
        self.caches
            .get(&self.engine.active_tab)
            .is_some_and(|cache| cache.retry.is_some())
    }

    pub(crate) fn retry_save(&mut self, sid: SessionId, cx: &mut Context<Self>) {
        if self.engine.active_tab != sid {
            return;
        }
        if let Some(request) = self
            .caches
            .get_mut(&sid)
            .and_then(|cache| cache.retry.take())
        {
            let task_id = self.engine.begin_export();
            self.prompt_export(task_id, sid, request.session, request.export, cx);
            cx.notify();
        }
    }

    fn finish_export(
        &mut self,
        task_id: TaskId,
        message: Notice,
        is_error: bool,
        retry: Option<SaveRequest>,
        cx: &mut Context<Self>,
    ) {
        self.accept_export(task_id, message, is_error, retry);
        cx.notify();
    }

    fn accept_export(
        &mut self,
        task_id: TaskId,
        message: Notice,
        is_error: bool,
        retry: Option<SaveRequest>,
    ) {
        let Some(sid) = self.engine.pending_export_session(task_id) else {
            return;
        };
        self.caches.entry(sid).or_default().retry = retry;
        self.engine.apply_event(AppEvent::ExportFinished {
            task_id,
            message,
            is_error,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::PreparedSession;
    use analyzer_inputs::{ExportRange, demo};

    #[test]
    fn clip_name_follows_the_confirmed_export_target() {
        use analyzer_inputs::MovieInventory as _;
        let session = analyzer_inputs::Inputs::from_bytes(
            "source.mp4",
            demo::build_edited_av2_mp4(&[(120, 0)], false),
            None,
        )
        .unwrap();
        let track = session.mp4_av2_tracks().next().unwrap().id;
        let range = ExportRange {
            start_frame: 1,
            end_frame: 3,
            snap_to_gop_idr: true,
        };
        assert_eq!(
            clip_name(&session, range.into()).as_deref(),
            Some("slice_1_3.mp4")
        );
        assert_eq!(
            clip_name(&session, range.av2_annex_b(track)).as_deref(),
            Some("slice_1_3.av2")
        );
    }

    #[test]
    fn update_restart_allows_open_sources_but_waits_for_writes_even_after_tab_close() {
        let mut store = EngineStore::new(
            analyzer_runtime::open_example(analyzer_decode::demo::example()).sessions,
        );
        assert!(store.engine.try_active_tab().is_some());
        assert!(store.can_restart());
        let task = store.engine.begin_export();
        store.active_exports += 1;
        assert!(!store.can_restart());
        store
            .engine
            .reduce(AppCommand::CloseTab(store.engine.active_tab));
        assert!(store.engine.pending_export_session(task).is_none());
        assert!(!store.can_restart());
        store.active_exports -= 1;
        assert!(store.can_restart());
    }

    #[test]
    fn retry_keeps_the_confirmed_snapshot_per_tab_and_ignores_stale_results() {
        let source = || {
            let session = analyzer_inputs::Inputs::from_bytes(
                "sample.flv",
                demo::build_demo_flv_bytes(),
                None,
            )
            .unwrap();
            ("sample".into(), None, PreparedSession::new(session))
        };
        let mut store = EngineStore::new(vec![source(), source()]);
        let sid = store.engine.active_tab;
        let session = store.active_tab().session.clone();
        let range = ExportRange {
            start_frame: 3,
            end_frame: 7,
            snap_to_gop_idr: false,
        };
        let snapshot = || SaveRequest {
            session: session.clone(),
            export: Export::Slice(range.into()),
        };
        let old = store.engine.begin_export();
        let current = store.engine.begin_export();
        assert!(store.engine.pending_export_session(old).is_none());
        store.accept_export(old, "ignored".into(), true, Some(snapshot()));
        assert!(!store.can_retry_save());
        store
            .engine
            .reduce(AppCommand::SwitchTab(store.engine.tabs[1].id));
        store.accept_export(
            current,
            "read-only directory".into(),
            true,
            Some(snapshot()),
        );
        assert!(!store.can_retry_save());
        assert!(store.active_tab().export_status.is_none());
        store.engine.reduce(AppCommand::SwitchTab(sid));
        store.engine.reduce(AppCommand::SetFrameRange((8, 9)));
        assert!(store.can_retry_save());
        assert_eq!(
            store
                .active_tab()
                .export_status
                .as_ref()
                .unwrap()
                .0
                .current(),
            "read-only directory"
        );
        let failed = store.caches[&sid].retry.as_ref().unwrap();
        assert!(Arc::ptr_eq(&failed.session, &session));
        assert!(matches!(failed.export, Export::Slice(r) if r == range.into()));
        let next = store.engine.begin_export();
        store.accept_export(next, "Saved".into(), false, None);
        assert!(!store.can_retry_save());
        store.accept_export(current, "ignored".into(), true, Some(snapshot()));
        assert!(!store.can_retry_save());
        assert_eq!(
            store
                .active_tab()
                .export_status
                .as_ref()
                .unwrap()
                .0
                .current(),
            "Saved"
        );
    }
}
