//! Project relay control and playback capabilities without giving protocol
//! servers access to jobs, client libraries or outbound addresses.
use http_server::config::{
    RelayCommand, RelayJobInfo, RelayManagement, RelayRejection, RelayRejectionKind, RelayReply,
};
use server_utils::playback::{Playback, Registration, SourceLease, SourceProvider, SourceReply};
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::PublicationKey,
};
use stream_relay::{
    ControlError, DemandCoordinator, DemandError, DemandLease, Direction, JobMonitor, JobPhase,
    PlanError, RelayHandle, RelayService,
};
use stream_types::{StreamIdentifier, TrackSelection};
use tokio::time::Instant;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

/// Inject the same demand owner into every live playback server on this node.
pub fn relay_playback(service: &RelayService) -> Playback {
    let demand = service.demand();
    if demand.is_empty() {
        Playback::default()
    } else {
        Playback::new(Sources(demand))
    }
}

struct Sources(DemandCoordinator);

fn source_lease(lease: DemandLease) -> SourceLease {
    let tracks = lease.tracks().cloned();
    let source = SourceLease::new(lease.key().clone(), lease);
    match tracks {
        Some(tracks) => source.with_tracks(tracks),
        None => source,
    }
}

impl SourceProvider for Sources {
    fn registration(&self, stream: &StreamIdentifier) -> Option<Registration<'_>> {
        self.0
            .registration(stream)
            .map(|slot| Box::pin(slot) as Registration<'_>)
    }

    fn is_mapped(&self, stream: &StreamIdentifier) -> bool {
        self.0.is_mapped(stream)
    }

    fn retain(&self, key: &PublicationKey) -> StreamCenterResult<Option<SourceLease>> {
        Ok(self.0.retain(key)?.map(source_lease))
    }

    fn acquire<'a>(
        &'a self,
        stream: &'a StreamIdentifier,
        tracks: TrackSelection,
    ) -> SourceReply<'a> {
        Box::pin(async move {
            let result = self.0.acquire(stream, tracks).await;
            if let Err(DemandError::Center(error)) = result {
                return Err(error);
            }
            let lease = result.ctx(StreamCenterError::Source, |error| {
                frame!("relay.acquire").with_reason(error.diagnostic())
            })?;
            Ok(lease.map(source_lease))
        })
    }
}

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
