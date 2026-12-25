//! Single task owner for checked routes, revisions and worker lifetimes.
use std::{collections::HashMap, sync::Arc};

use stream_center::stream_center::StreamCenterHandle;
use tokio::{
    sync::{mpsc, watch},
    task::{Id, JoinError, JoinSet},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, log_failure};

use super::{
    ControlError, Job, JobMonitor, JobPhase, JobStatus, RelayHandle, ServiceError, WorkerExit,
    control::{Command, Mutation, Response},
    demand::{Demand, DemandCoordinator},
    status_code,
};
use crate::{Activation, RelayPlan, Transfer};

struct Entry {
    job: Arc<Job>,
    state: State,
}

enum State {
    Idle,
    Running {
        task: Id,
        stop: CancellationToken,
    },
    Closing {
        task: Id,
        delete: bool,
        replies: Vec<Command>,
    },
    // Do not reassign a name on a lost release acknowledgement or worker panic.
    Unconfirmed,
}

impl Entry {
    fn new(
        id: String,
        template: Option<String>,
        transfer: Arc<Transfer>,
        demand: Option<Arc<Demand>>,
    ) -> Self {
        Self {
            job: Arc::new(Job {
                id,
                template,
                demand,
                transfer,
                revision: Uuid::now_v7(),
                status: watch::Sender::new(JobStatus::default()),
            }),
            state: State::Idle,
        }
    }

    fn launch(
        &mut self,
        center: &StreamCenterHandle,
        workers: &mut Workers,
        shutdown: &CancellationToken,
    ) {
        let job = self.job.clone();
        let center = center.clone();
        let stop = shutdown.child_token();
        let cancellation = stop.clone();
        let task = workers
            .spawn(async move { job.run(&center, &cancellation).await })
            .id();
        self.state = State::Running { task, stop };
    }

    fn owns(&self, id: Id) -> bool {
        matches!(self.state, State::Running { task, .. } | State::Closing { task, .. } if task == id)
    }
}

type Workers = JoinSet<WorkerExit>;
type Exit = Result<(Id, WorkerExit), JoinError>;

pub struct RelayService {
    center: StreamCenterHandle,
    entries: Vec<Entry>,
    templates: HashMap<String, Arc<Transfer>>,
    handle: RelayHandle,
    commands: mpsc::Receiver<Command>,
    directory: watch::Sender<Vec<JobMonitor>>,
    workers: Workers,
}

impl RelayService {
    /// Prepare without spawning tasks or dialing any endpoints.
    pub fn new(center: StreamCenterHandle, plan: RelayPlan) -> Self {
        let mut entries = Vec::new();
        let mut templates = HashMap::new();
        for (id, transfer, activation) in plan.routes {
            match activation {
                Activation::Always | Activation::OnDemand => {
                    let demand = (activation == Activation::OnDemand)
                        .then(|| Arc::new(Demand::new(plan.idle)));
                    entries.push(Entry::new(id, None, Arc::new(transfer), demand));
                }
                Activation::Manual => {
                    templates.insert(id, Arc::new(transfer));
                }
            }
        }
        let (directory, jobs) = watch::channel(entries.iter().map(|e| e.job.monitor()).collect());
        let (handle, commands) = RelayHandle::new(jobs);
        Self {
            center,
            entries,
            templates,
            handle,
            commands,
            directory,
            workers: JoinSet::new(),
        }
    }

    /// Only authorized playback adapters receive this capability.
    pub fn demand(&self) -> DemandCoordinator {
        DemandCoordinator::new(
            self.center.clone(),
            self.entries.iter().map(|e| e.job.as_ref()),
        )
    }

    pub fn handle(&self) -> RelayHandle {
        self.handle.clone()
    }

    pub fn watch(&self, id: &str) -> Option<JobMonitor> {
        self.handle.watch(id)
    }

    fn publish_directory(&self) {
        self.directory
            .send_replace(self.entries.iter().map(|e| e.job.monitor()).collect());
    }

    /// Wait for commands even when there were no jobs at startup. Never await
    /// a worker inside a command handler, especially on Stop and Delete.
    pub async fn run_until(mut self, shutdown: CancellationToken) -> Result<(), ServiceError> {
        if !shutdown.is_cancelled() {
            for entry in &mut self.entries {
                entry.launch(&self.center, &mut self.workers, &shutdown);
            }
        }
        let mut result = Ok(());
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                Some(exit) = self.workers.join_next_with_id(), if !self.workers.is_empty() => {
                    result = result.and(self.complete(exit));
                }
                Some(cmd) = self.commands.recv() => self.apply(cmd, &shutdown),
            }
        }
        self.commands.close();
        while let Some(cmd) = self.commands.recv().await {
            cmd.reply(Err(ControlError::Closed));
        }
        while let Some(exit) = self.workers.join_next_with_id().await {
            result = result.and(self.complete(exit));
        }
        result
    }

    fn create(&mut self, id: &str, template: &str, shutdown: &CancellationToken) -> Response {
        if let Some(entry) = self.entries.iter().find(|e| e.job.id == id) {
            return if entry.job.template.as_deref() == Some(template) {
                match entry.state {
                    State::Closing { .. } => Err(ControlError::Releasing),
                    State::Unconfirmed => Err(ControlError::Unconfirmed),
                    _ => Ok(entry.job.monitor()),
                }
            } else {
                Err(ControlError::Conflict)
            };
        }
        let route = self
            .templates
            .get(template)
            .ok_or(ControlError::UnknownTemplate)?;
        // Stopped jobs still own their route. Restart cannot invalidate a
        // decision made for another stream in the meantime.
        RelayPlan::check_routes(
            self.entries
                .iter()
                .map(|e| e.job.transfer.as_ref())
                .chain(std::iter::once(route.as_ref())),
        )?;
        let mut entry = Entry::new(id.into(), Some(template.into()), route.clone(), None);
        let monitor = entry.job.monitor();
        entry.launch(&self.center, &mut self.workers, shutdown);
        self.entries.push(entry);
        self.publish_directory();
        Ok(monitor)
    }

    fn apply(&mut self, cmd: Command, shutdown: &CancellationToken) {
        if shutdown.is_cancelled() {
            return cmd.reply(Err(ControlError::Closed));
        }
        if cmd.deadline <= Instant::now() {
            return cmd.reply(Err(ControlError::Expired));
        }
        if cmd.reply.is_closed()
            && matches!(cmd.action, Mutation::Create { .. } | Mutation::Start(_))
        {
            return;
        }
        let revision = match &cmd.action {
            Mutation::Create { template } => {
                let result = self.create(&cmd.id, template, shutdown);
                return cmd.reply(result);
            }
            Mutation::Start(v) | Mutation::Stop(v) | Mutation::Delete(v) => *v,
        };
        let Some(i) = self.entries.iter().position(|e| e.job.id == cmd.id) else {
            return cmd.reply(Err(ControlError::NotFound));
        };
        let entry = &mut self.entries[i];
        if entry.job.revision != revision {
            return cmd.reply(Err(ControlError::Stale));
        }
        if matches!(entry.state, State::Unconfirmed) {
            return cmd.reply(Err(ControlError::Unconfirmed));
        }
        let delete = matches!(cmd.action, Mutation::Delete(_));
        if entry.job.demand.is_some() || (delete && entry.job.template.is_none()) {
            return cmd.reply(Err(ControlError::Configured));
        }
        if let State::Closing {
            delete: pending,
            replies,
            ..
        } = &mut entry.state
        {
            if *pending == delete && !matches!(cmd.action, Mutation::Start(_)) {
                replies.push(cmd);
            } else {
                cmd.reply(Err(ControlError::Releasing));
            }
            return;
        }
        if matches!(cmd.action, Mutation::Start(_)) {
            if matches!(entry.state, State::Idle) {
                let previous = &entry.job;
                *entry = Entry::new(
                    previous.id.clone(),
                    previous.template.clone(),
                    previous.transfer.clone(),
                    None,
                );
                entry.launch(&self.center, &mut self.workers, shutdown);
                self.publish_directory();
            }
            return cmd.reply(Ok(self.entries[i].job.monitor()));
        }
        if let State::Running { task, stop } = &entry.state {
            stop.cancel();
            entry.state = State::Closing {
                task: *task,
                delete,
                replies: vec![cmd],
            };
            return;
        }
        let monitor = entry.job.monitor();
        if delete {
            self.entries.remove(i);
            self.publish_directory();
        }
        cmd.reply(Ok(monitor));
    }

    fn complete(&mut self, exit: Exit) -> Result<(), ServiceError> {
        let task = match &exit {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        let i = self
            .entries
            .iter()
            .position(|e| e.owns(task))
            .expect("registered relay worker");
        let entry = &mut self.entries[i];
        let (failure, result) = match exit {
            Ok((_, WorkerExit::Stopped)) => (None, Ok(())),
            Ok((_, WorkerExit::Failed(code))) => (Some(code), Ok(())),
            Ok((_, WorkerExit::Unconfirmed(source))) => (
                Some(status_code(&source, "relay.failed")),
                Err(ServiceError::Release {
                    job_id: entry.job.id.clone(),
                    source,
                }),
            ),
            Err(source) => {
                let error = ServiceError::Worker {
                    job_id: entry.job.id.clone(),
                    source,
                };
                log_failure!(
                    ERROR,
                    "relay.worker",
                    &error,
                    error.diagnostic_or("relay.worker_exit"),
                    "relay worker terminated unexpectedly",
                    job_id = entry.job.id.as_str(),
                    revision = tracing::field::display(entry.job.revision)
                );
                (Some("relay.worker_exit"), Err(error))
            }
        };
        let next = if result.is_ok() {
            State::Idle
        } else {
            State::Unconfirmed
        };
        let previous = std::mem::replace(&mut entry.state, next);
        entry.job.status.send_modify(|status| {
            status.retry_at = None;
            if result.is_ok() {
                status.claiming = false;
            }
            if let Some(code) = failure {
                status.last_error = Some(code);
                status.phase = JobPhase::Failed;
            } else {
                status.phase = JobPhase::Stopped;
            }
        });
        if let State::Closing {
            delete, replies, ..
        } = previous
        {
            let monitor = entry.job.monitor();
            if delete && result.is_ok() {
                self.entries.remove(i);
                self.publish_directory();
            }
            for reply in replies {
                reply.reply(if result.is_ok() {
                    Ok(monitor.clone())
                } else {
                    Err(ControlError::Unconfirmed)
                });
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Pull, RelayError};
    use stream_center::{errors::StreamCenterError, stream_center::StreamCenter};
    use stream_types::StreamIdentifier;
    use tokio::time::Duration;

    #[tokio::test]
    async fn unconfirmed_exit_publishes_failure_only_with_restart_quarantined() {
        let local = StreamIdentifier::new("live".into(), "edge".into()).unwrap();
        let pull = Pull::try_new("rtmp://localhost/live/input", local).unwrap();
        let plan = RelayPlan::try_new(vec![("edge".into(), Transfer::Pull(pull))]).unwrap();
        let mut owner = RelayService::new(StreamCenter::new().handle(), plan);
        let handle = owner.handle();
        let monitor = handle.watch("edge").unwrap();
        let stop = CancellationToken::new();
        let task = owner
            .workers
            .spawn(async {
                WorkerExit::Unconfirmed(Box::new(RelayError::Close(StreamCenterError::Closed)))
            })
            .id();
        owner.entries[0].state = State::Running {
            task,
            stop: stop.clone(),
        };
        let exit = owner.workers.join_next_with_id().await.unwrap();
        assert_ne!(monitor.snapshot().phase, JobPhase::Failed);
        assert!(matches!(
            owner.complete(exit),
            Err(ServiceError::Release { .. })
        ));
        assert_eq!(monitor.snapshot().phase, JobPhase::Failed);
        let (reply, ()) = tokio::join!(
            handle.start(
                "edge",
                monitor.revision,
                Instant::now() + Duration::from_secs(1)
            ),
            async {
                let command = owner.commands.recv().await.unwrap();
                owner.apply(command, &stop);
            }
        );
        assert!(matches!(reply, Err(ControlError::Unconfirmed)));
        assert!(owner.workers.is_empty());
    }
}
