//! At most one contextual replay is in flight. The app owns its cancellation
//! token, the exact tree it may replace, and the latest requested field.
use std::thread::{self, JoinHandle};
use std::time::Instant;

use analyzer_app::{SessionId, SessionState, WorkspaceEngine, session_state::UnitResult};

use super::Syntax;
use crate::Error;

#[derive(Default)]
pub(crate) struct UnitWorker {
    task: Option<Running>,
    seconds: u64,
}

struct Running {
    session: SessionId,
    thread: JoinHandle<Option<UnitResult>>,
    started: Instant,
}

impl UnitWorker {
    pub fn busy(&self) -> bool {
        self.task.is_some()
    }

    pub fn status(&self, tab: &SessionState) -> String {
        if tab
            .selection
            .selected_node_id
            .is_some_and(|id| tab.unit_loading(id))
        {
            format!(
                "Reading contextual syntax…  {}s  ·  Enter cancels in tree or bytes",
                self.seconds
            )
        } else {
            "Cancelling contextual syntax…".into()
        }
    }

    pub fn poll(
        &mut self,
        engine: &mut WorkspaceEngine,
        syntax: &mut Syntax,
    ) -> Result<bool, Error> {
        if engine.try_active_tab().is_some() {
            engine.active_tab_mut().reconcile_unit_request();
        }
        let mut changed = false;
        if let Some(task) = &self.task {
            if !task.thread.is_finished() {
                let elapsed = task.started.elapsed().as_secs();
                return Ok(std::mem::replace(&mut self.seconds, elapsed) != elapsed);
            }
            let Running {
                session, thread, ..
            } = self.task.take().expect("completed job");
            changed = true;
            if let Some(result) = thread.join().map_err(|_| Error::Worker)?
                && let Some(tab) = engine.tab_by_id_mut(session)
            {
                // The new page has different node IDs and a different arena,
                // but the picked bit still belongs to the same raw buffer.
                let pick = syntax.bytes.picked_bit(tab);
                if tab.finish_unit(result)
                    && let Some(pos) = pick
                    && tab.selection.selected_byte_offset == Some(pos.byte as usize)
                {
                    syntax.bytes.bind_pick(tab, pos);
                }
            }
        }
        if let Some(tab) = engine.try_active_tab()
            && let Some(job) = tab.unit_job()
        {
            let thread = thread::Builder::new()
                .name("analyzer-syntax".into())
                .spawn(move || job.run())
                .map_err(Error::StartWorker)?;
            self.seconds = 0;
            self.task = Some(Running {
                session: tab.id,
                thread,
                started: Instant::now(),
            });
            changed = true;
        }
        Ok(changed)
    }

    pub fn close(&mut self, engine: &mut WorkspaceEngine) -> Result<(), Error> {
        if let Some(Running {
            session, thread, ..
        }) = self.task.take()
        {
            if let Some(tab) = engine.tab_by_id_mut(session) {
                tab.cancel_unit_request();
            }
            thread.join().map_err(|_| Error::Worker)?;
        }
        Ok(())
    }
}

impl Drop for UnitWorker {
    fn drop(&mut self) {
        // In Workspace the engine (and thus every cancellation token) drops first.
        if let Some(Running {
            session, thread, ..
        }) = self.task.take()
            && thread.join().is_err()
        {
            tracing::error!(
                session = session.0,
                "syntax worker panicked during teardown"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use analyzer_app::{AnalysisView, AppCommand, Location};
    use analyzer_core::EntityAnchor;
    use analyzer_inputs::Inputs;

    use super::*;

    fn open() -> WorkspaceEngine {
        let bytes = include_bytes!("../../../decode/tests/vp8.ivf");
        let session = Inputs::from_bytes("video.ivf", bytes.to_vec().into(), None).unwrap();
        let unit = session.frames[0].sub_units[0];
        let mut engine = WorkspaceEngine::new(vec![("video".into(), None, session)])
            .0
            .with_playback(analyzer_decode::playback());
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::SubUnit(unit),
        });
        let view = engine.active_tab().inspect_view.clone().unwrap();
        let branch = view.tree.find_by_path("compressed_partitions").unwrap().id;
        engine.reduce(AppCommand::Locate(Location::Field {
            target: view.target,
            id: branch,
        }));
        engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        assert!(engine.active_tab().unit_job().is_some());
        engine
    }

    fn finish(worker: &mut UnitWorker, engine: &mut WorkspaceEngine, syntax: &mut Syntax) {
        let until = Instant::now() + Duration::from_secs(10);
        while worker.busy() {
            assert!(Instant::now() < until);
            worker.poll(engine, syntax).unwrap();
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn publishes_only_to_the_requesting_tree() {
        let mut engine = open();
        let mut syntax = Syntax::default();
        let initial = engine.active_tab().inspect_view.clone().unwrap();
        let mut worker = UnitWorker::default();
        assert!(worker.poll(&mut engine, &mut syntax).unwrap());
        finish(&mut worker, &mut engine, &mut syntax);
        let after = engine.active_tab().inspect_view.as_ref().unwrap();
        assert!(
            after.tree.nodes.len() > initial.tree.nodes.len()
                || engine.active_tab().attachment_depth() > 0
        );
        assert!(engine.active_tab().unit_job().is_none());

        let mut engine = open();
        worker.poll(&mut engine, &mut syntax).unwrap();
        engine.reduce(AppCommand::StepFrame(1));
        let position = engine.active_tab().current_position();
        finish(&mut worker, &mut engine, &mut syntax);
        assert_eq!(engine.active_tab().current_position(), position);
        assert!(engine.active_tab().unit_job().is_none());

        let mut engine = open();
        worker.poll(&mut engine, &mut syntax).unwrap();
        worker.close(&mut engine).unwrap();
        assert!(!worker.busy() && engine.active_tab().unit_job().is_none());
    }

    #[test]
    fn exact_bit_survives_a_new_arena_and_enter_cancels_from_bytes() {
        use crossterm::event::KeyCode::Enter;
        let mut engine = open();
        let mut syntax = Syntax::default();
        let command = syntax.key(Enter, engine.active_tab(), true).unwrap();
        engine.reduce(command);
        assert!(engine.active_tab().unit_job().is_none());

        let initial = engine.active_tab().inspect_view.clone().unwrap();
        let start = initial
            .tree
            .find_by_path("compressed_partitions")
            .unwrap()
            .span
            .start;
        let pos = wire_codec::BitPos::new(start.byte, 7);
        syntax.remember_bit(engine.active_tab(), pos);
        engine.reduce(AppCommand::SelectBit(pos));
        let mut worker = UnitWorker::default();
        assert!(worker.poll(&mut engine, &mut syntax).unwrap());
        finish(&mut worker, &mut engine, &mut syntax);
        let tab = engine.active_tab();
        assert!(!std::sync::Arc::ptr_eq(
            &initial,
            tab.inspect_view.as_ref().unwrap()
        ));
        assert_eq!(syntax.bytes.picked_bit(tab), Some(pos));
        engine.reduce(AppCommand::StepFrame(1));
        assert!(syntax.bytes.picked_bit(engine.active_tab()).is_none());
    }
}
