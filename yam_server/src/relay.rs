//! Project relay facts into the HTTP management API without giving protocol
//! servers access to jobs, client libraries or outbound addresses.
use http_server::config::{
    RelayCommand, RelayJobInfo, RelayManagement, RelayRejection, RelayRejectionKind, RelayReply,
};
use stream_relay::{ControlError, Direction, JobMonitor, JobPhase, PlanError, RelayHandle};
use tokio::time::Instant;
use yams_diagnostics::Diagnostic;

pub(crate) struct Management(pub(crate) RelayHandle);

fn project(job: JobMonitor) -> RelayJobInfo {
    let now = Instant::now();
    let status = job.snapshot();
    let phase = match status.phase {
        JobPhase::Pending => "pending",
        JobPhase::Dormant => "dormant",
        JobPhase::Waiting => "waiting",
        JobPhase::Connecting => "connecting",
        JobPhase::Delivering => "delivering",
        JobPhase::Releasing => "releasing",
        JobPhase::Backoff => "backoff",
        JobPhase::Failed => "failed",
        JobPhase::Stopped => "stopped",
    };
    RelayJobInfo {
        demand: job.demand(),
        id: job.id,
        revision: job.revision,
        managed: job.template.is_some(),
        template: job.template,
        direction: match job.direction {
            Direction::Pull => "pull",
            Direction::Push => "push",
        },
        protocol: job.protocol.as_str(),
        app: job.local.app().to_owned(),
        stream: job.local.stream_name().to_owned(),
        phase,
        attempts: status.attempts,
        retries: status.retries,
        session_id: status.session_id.map(|id| id.to_string()),
        publication_id: status.publication.map(|id| id.to_string()),
        samples: status.samples,
        last_error: status.last_error,
        retry_in_ms: status
            .retry_at
            .map(|at| at.saturating_duration_since(now).as_millis() as u64),
    }
}

fn reject(error: ControlError) -> RelayRejection {
    use RelayRejectionKind::*;
    let code = error.diagnostic_or("relay.control").code();
    let kind = match error {
        ControlError::Plan(PlanError::InvalidId) => Invalid,
        ControlError::NotFound | ControlError::UnknownTemplate => Missing,
        ControlError::Stale => Stale,
        ControlError::Plan(PlanError::Capacity) | ControlError::Busy | ControlError::Closed => Busy,
        ControlError::Plan(_)
        | ControlError::Conflict
        | ControlError::Configured
        | ControlError::Releasing => Conflict,
        ControlError::Expired => Expired,
        ControlError::Unconfirmed => Unconfirmed,
        ControlError::OutcomeUnknown => Unknown,
    };
    RelayRejection {
        kind,
        code,
        source: Box::new(error),
    }
}

impl RelayManagement for Management {
    fn jobs(&self) -> Vec<RelayJobInfo> {
        self.0.monitors().into_iter().map(project).collect()
    }

    fn execute(&self, action: RelayCommand, deadline: Instant) -> RelayReply<'_> {
        Box::pin(async move {
            match action {
                RelayCommand::Create { id, template } => {
                    self.0.create(&id, &template, deadline).await
                }
                RelayCommand::Start { id, revision } => self.0.start(&id, revision, deadline).await,
                RelayCommand::Stop { id, revision } => self.0.stop(&id, revision, deadline).await,
                RelayCommand::Delete { id, revision } => {
                    self.0.delete(&id, revision, deadline).await
                }
            }
            .map(project)
            .map_err(reject)
        })
    }
}
