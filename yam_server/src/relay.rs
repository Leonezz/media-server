//! Project relay facts into the HTTP management API without giving protocol
//! servers access to jobs, client libraries or outbound addresses.
use std::sync::Arc;

use http_server::config::{RelayJobInfo, RelayStatusGetter};
use stream_relay::{Direction, JobPhase, RelayService};
use tokio::time::Instant;

pub(crate) fn status_getter(service: &RelayService) -> RelayStatusGetter {
    let handle = service.handle();
    Arc::new(move || {
        let now = Instant::now();
        handle
            .monitors()
            .into_iter()
            .map(|job| {
                let status = job.snapshot();
                let phase = match status.phase {
                    JobPhase::Pending => "pending",
                    JobPhase::Waiting => "waiting",
                    JobPhase::Connecting => "connecting",
                    JobPhase::Delivering => "delivering",
                    JobPhase::Releasing => "releasing",
                    JobPhase::Backoff => "backoff",
                    JobPhase::Failed => "failed",
                    JobPhase::Stopped => "stopped",
                };
                RelayJobInfo {
                    id: job.id,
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
            })
            .collect()
    })
}
