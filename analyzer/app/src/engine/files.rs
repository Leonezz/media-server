//! A file job owns its input paths until cancellation or completion. Only
//! the foreground request may publish a retry, paired with its own error.
//! Every active job protects its inputs even before a tab exists.
use super::*;
use rust_i18n::t;

impl WorkspaceEngine {
    pub(super) fn clear_status(&mut self) {
        self.status_message = None;
        self.retry_paths.clear();
    }

    pub fn retry_paths(&self) -> &[PathBuf] {
        &self.retry_paths
    }

    pub fn opening_paths(&self, task: TaskId) -> Option<&[PathBuf]> {
        match self.pending.get(&task)? {
            PendingTask::OpenFiles { paths, .. } => Some(paths),
            _ => None,
        }
    }

    /// Recompute at save confirmation, including the time between accepting
    /// an Open command and publishing its first readable prefix.
    pub fn protected_recordings(&self) -> Vec<PathBuf> {
        let mut paths: Vec<_> = self
            .tabs
            .iter()
            .filter_map(|t| t.source_path.as_ref())
            .chain(
                self.pending
                    .keys()
                    .filter_map(|&task| self.opening_paths(task))
                    .flatten(),
            )
            .cloned()
            .collect();
        paths.extend(
            self.tabs
                .iter()
                .flat_map(|t| t.session.source.input_files().cloned()),
        );
        paths.sort_unstable();
        paths.dedup();
        paths
    }

    pub(super) fn open_files(&mut self, paths: Vec<PathBuf>) -> AppEffect {
        self.clear_status();
        let task_id = self.alloc_task_id(PendingTask::OpenFiles {
            paths: paths.clone(),
            preview: None,
        });
        self.latest_open = Some(task_id);
        AppEffect::OpenFiles { task_id, paths }
    }

    fn take_open(&mut self, id: TaskId) -> Option<(Option<SessionId>, Vec<PathBuf>)> {
        self.opening_paths(id)?;
        let PendingTask::OpenFiles { preview, paths } = self.pending.remove(&id)? else {
            return None;
        };
        Some((preview, paths))
    }

    pub(super) fn cancel_file_open(&mut self, id: TaskId, effects: &mut Vec<AppEffect>) {
        let Some((preview, paths)) = self.take_open(id) else {
            return;
        };
        if let Some(tab) = preview.and_then(|sid| self.tab_by_id_mut(sid))
            && let Some(coverage) = &mut tab.coverage
        {
            coverage.task = None;
            tab.requested_time = None;
        }
        if self.latest_open == Some(id) {
            self.latest_open = None;
            self.set_status(
                Notice::new(|locale| t!("index_cancelled", locale = locale)),
                false,
            );
            // A partial tab offers its own Reopen file action.
            if preview.is_none() {
                self.retry_paths = paths;
            }
        }
        effects.push(AppEffect::CancelOpen(id));
    }

    fn extend_file(
        &mut self,
        sid: SessionId,
        session: PreparedSession,
        complete: bool,
        effects: &mut Vec<AppEffect>,
    ) {
        let Some(tab) = self.tab_by_id_mut(sid) else {
            return;
        };
        let revision = tab.session.revision;
        effects.extend(tab.extend_recording(session, complete));
        if tab.session.revision != revision
            && (self.active_tab == sid || self.secondary_tab == Some(sid))
        {
            self.sync_secondary_if_linked(effects);
        }
    }

    pub(super) fn publish_file_prefix(
        &mut self,
        id: TaskId,
        title: String,
        path: PathBuf,
        total_bytes: usize,
        session: PreparedSession,
        effects: &mut Vec<AppEffect>,
    ) {
        let Some(PendingTask::OpenFiles { preview, paths }) = self.pending.get(&id) else {
            return;
        };
        if paths.as_slice() != std::slice::from_ref(&path) {
            return;
        }
        if let Some(sid) = *preview {
            self.extend_file(sid, session, false, effects);
            return;
        }
        let sid = self.alloc_session_id();
        let (mut tab, initial) =
            SessionState::from_prepared(sid, title, Some(path), false, session);
        tab.coverage = Some(crate::FileCoverage {
            task: Some(id),
            total_bytes,
        });
        if let Some(PendingTask::OpenFiles { preview, .. }) = self.pending.get_mut(&id) {
            *preview = Some(sid);
        }
        self.push_tab(tab);
        effects.extend(initial);
        if self.latest_open == Some(id) {
            self.switch_to(sid, effects);
        }
    }

    pub(super) fn finish_file_open(
        &mut self,
        id: TaskId,
        sessions: Vec<(String, Option<PathBuf>, PreparedSession)>,
        errors: Vec<Notice>,
        effects: &mut Vec<AppEffect>,
    ) {
        let Some((preview, mut paths)) = self.take_open(id) else {
            return;
        };
        let foreground = self.latest_open == Some(id);
        if foreground && !errors.is_empty() {
            let opened: std::collections::HashSet<_> =
                sessions.iter().filter_map(|(_, p, _)| p.as_ref()).collect();
            paths.retain(|path| !opened.contains(path));
        }
        let mut last = None;
        if let Some(sid) = preview {
            if let Some((_, _, session)) = sessions.into_iter().next() {
                self.extend_file(sid, session, true, effects);
            }
            // On failure or a mismatched source retain a clearly marked prefix.
            if let Some(coverage) = self
                .tab_by_id_mut(sid)
                .and_then(|tab| tab.coverage.as_mut())
            {
                coverage.task = None;
            }
        } else {
            for (title, path, session) in sessions {
                let sid = self.alloc_session_id();
                let (tab, init) = SessionState::from_prepared(sid, title, path, false, session);
                self.push_tab(tab);
                effects.extend(init);
                last = Some(sid);
            }
        }
        if foreground {
            self.latest_open = None;
            if let Some(sid) = last {
                self.switch_to(sid, effects);
            }
            if errors.is_empty() {
                self.clear_status();
            } else {
                let failures = Notice::new(|language| {
                    errors
                        .iter()
                        .map(|error| error.text(language))
                        .collect::<Vec<_>>()
                        .join(" | ")
                });
                self.set_status(failures, true);
                self.retry_paths = paths;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::{ByteSource, FrameId, SessionBuilder, SessionOrigin, demo, ingest};

    fn begin(engine: &mut WorkspaceEngine, names: &[&str]) -> TaskId {
        let effects = engine.reduce(AppCommand::OpenPaths(
            names.iter().map(PathBuf::from).collect(),
        ));
        let AppEffect::OpenFiles { task_id, .. } = effects[0] else {
            panic!()
        };
        task_id
    }

    fn recording() -> AnalysisSession {
        analyzer_inputs::Inputs::from_bytes("sample.flv", demo::build_demo_flv_bytes(), None)
            .unwrap()
    }

    fn failure(task_id: TaskId, name: &str) -> AppEvent {
        AppEvent::FilesOpened {
            task_id,
            sessions: vec![],
            errors: vec![Notice::new(|_| format!("Could not open {name}"))],
        }
    }

    #[test]
    fn retry_uses_the_failed_request_once_even_before_the_first_tab_opens() {
        let (mut engine, _) = WorkspaceEngine::new(vec![]);
        assert!(engine.reduce(AppCommand::RetryOpenFiles).is_empty());
        let failed = begin(&mut engine, &["source.obu"]);
        engine.apply_event(failure(failed, "source.obu"));
        let effects = engine.reduce(AppCommand::RetryOpenFiles);
        let [AppEffect::OpenFiles { task_id, paths }] = effects.as_slice() else {
            panic!("retry should reopen the source");
        };
        assert_ne!(*task_id, failed);
        assert_eq!(paths, &[PathBuf::from("source.obu")]);
        assert!(engine.reduce(AppCommand::RetryOpenFiles).is_empty());
        engine.apply_event(failure(*task_id, "source.obu"));
        assert_eq!(engine.retry_paths(), paths);
    }

    #[test]
    fn retry_targets_follow_the_visible_error_under_reordered_completions() {
        let (mut engine, _) = WorkspaceEngine::new(vec![]);
        let slow = begin(&mut engine, &["earlier.flv"]);
        let newest = begin(&mut engine, &["loaded.flv", "missing.flv"]);
        let mut event = failure(newest, "missing.flv");
        if let AppEvent::FilesOpened { sessions, .. } = &mut event {
            sessions.push((
                "loaded".into(),
                Some("loaded.flv".into()),
                PreparedSession::new(recording()),
            ));
        }
        engine.apply_event(event);
        engine.apply_event(failure(slow, "earlier.flv"));
        assert_eq!(engine.retry_paths(), [PathBuf::from("missing.flv")]);
        assert_eq!(
            engine.status_message,
            Some(("Could not open missing.flv".into(), true))
        );
        assert_eq!(engine.protected_recordings(), [PathBuf::from("loaded.flv")]);
        let effects = engine.reduce(AppCommand::RetryOpenFiles);
        let [AppEffect::OpenFiles { task_id, paths }] = effects.as_slice() else {
            panic!("only the latest failed path should be retried");
        };
        assert_eq!(paths, &[PathBuf::from("missing.flv")]);
        engine.apply_event(failure(*task_id, "missing.flv"));
        engine.set_status("different operation", true);
        assert!(engine.retry_paths().is_empty());
    }

    #[test]
    fn closing_an_older_preview_keeps_the_current_retry_and_retires_its_own_input() {
        let (mut engine, _) = WorkspaceEngine::new(vec![]);
        let active = begin(&mut engine, &["preview.flv"]);
        engine.apply_event(AppEvent::FilePrefix {
            task_id: active,
            title: "preview".to_owned(),
            path: "preview.flv".into(),
            total_bytes: 9000,
            session: PreparedSession::new(recording()),
        });
        let preview = engine.active_tab;
        assert_eq!(
            engine.protected_recordings(),
            [PathBuf::from("preview.flv")]
        );
        let failed = begin(&mut engine, &["failed.flv"]);
        engine.apply_event(failure(failed, "failed.flv"));
        assert!(
            engine
                .reduce(AppCommand::CloseTab(preview))
                .contains(&AppEffect::CancelOpen(active))
        );
        engine.apply_event(failure(active, "preview.flv"));
        assert!(engine.protected_recordings().is_empty());
        assert_eq!(engine.retry_paths(), [PathBuf::from("failed.flv")]);
        assert_eq!(
            engine.status_message,
            Some(("Could not open failed.flv".into(), true))
        );
        let next = begin(&mut engine, &["retry.flv"]);
        engine.reduce(AppCommand::CancelOpen(next));
        assert_eq!(engine.retry_paths(), [PathBuf::from("retry.flv")]);
        assert!(engine.protected_recordings().is_empty());
        engine.reduce(AppCommand::ClearStatus);
        assert!(engine.retry_paths().is_empty());
    }

    #[test]
    fn locked_comparison_catches_up_on_both_prefix_and_completion_without_moving_the_primary() {
        let source = recording();
        let end = |n: usize| source.frames[n].byte_range.end + 4;
        let raw = demo::build_demo_flv_bytes();
        let mut builder =
            SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording);
        let mut prepare = |len| {
            let source = ByteSource::from_bytes("b.flv", raw.slice(..len));
            let mut draft = ingest::ingest_source(&source, analyzer_inputs::formats::FLV).unwrap();
            PreparedSession::new(builder.snapshot_appended(source, &mut draft).unwrap())
        };
        let first = prepare(end(5));
        let middle = prepare(end(8));
        let last = prepare(raw.len());
        let (mut engine, _) = WorkspaceEngine::new(vec![("a".into(), None, source)]);
        let primary = engine.active_tab;
        let task_id = begin(&mut engine, &["b.flv"]);
        let prefix = |session| AppEvent::FilePrefix {
            task_id,
            title: "b".into(),
            path: "b.flv".into(),
            total_bytes: raw.len(),
            session,
        };
        engine.apply_event(prefix(first));
        let secondary = engine.active_tab;
        engine.reduce(AppCommand::SwitchTab(primary));
        let initial = engine.active_tab().current_position();
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(12))));
        engine.reduce(AppCommand::SetSecondaryTab(Some(secondary)));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::FrameIndex,
            locked: true,
        }));
        let selected = engine.active_tab().current_position();
        let assert_pair = |engine: &WorkspaceEngine, n| {
            assert_eq!(engine.active_tab, primary);
            assert_eq!(engine.active_tab().current_position(), selected);
            let expected = EntityAnchor::Frame(FrameId(n));
            assert_eq!(engine.secondary_tab().unwrap().selection.anchor, expected);
            assert_eq!(engine.comparison_match().unwrap().anchor, expected);
        };
        assert_pair(&engine, 5);
        engine.apply_event(prefix(middle));
        assert_pair(&engine, 8);
        engine.apply_event(AppEvent::FilesOpened {
            task_id,
            sessions: vec![("b".into(), Some("b.flv".into()), last)],
            errors: vec![],
        });
        assert_pair(&engine, 12);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), initial);
    }
}
