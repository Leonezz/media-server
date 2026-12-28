//! Watch one media server and replace its scheduling view over HTTP. No
//! credentials, media or deployment-specific listener list are stored here.
use std::time::Duration;

use cluster_types::{HEARTBEAT_INTERVAL, NodeReport, node::Event};
use tokio::{
    sync::watch::{Receiver, Sender, channel},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use yams_diagnostics::{Diagnostic, FailureCount, log_failure};

mod error;
mod http;
mod view;
mod watch;

pub use error::AgentError;
use http::Endpoint;
use view::View;
use watch::Watch;

const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(12);
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// The host owns cancellation, runtime, signals and logging.
pub struct Agent {
    server: Endpoint,
    scheduler: Endpoint,
}

impl Agent {
    pub fn try_new(server: &str, scheduler: &str) -> Result<Self, AgentError> {
        Ok(Self {
            server: Endpoint::try_new(server)?,
            scheduler: Endpoint::try_new(scheduler)?,
        })
    }

    /// Transport failures discard only this watch. Every new watch re-reads
    /// discovery and must reach its own synced barrier before advertising.
    pub async fn run(self, shutdown: CancellationToken) {
        let mut failures = FailureCount::default();
        let mut reports = FailureCount::default();
        loop {
            let ready = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                result = self.synchronize() => result,
            };
            let result = match ready {
                Ok((watch, view)) => {
                    let id = view.instance;
                    tracing::info!(operation = "agent.sync", instance_id = %id, "node watch synchronized");
                    let (tx, rx) = channel(view);
                    // A single writer owns the view. While one PUT is pending
                    // newer changes coalesce. Dropping tx ends the reporter
                    // after that PUT, so withdrawal cannot overtake it.
                    let observe = async {
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => Ok(()),
                            result = follow(watch, tx) => result,
                        }
                    };
                    let (end, ()) = tokio::join!(observe, self.forward(id, rx, &mut reports));
                    end
                }
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => return,
                Err(AgentError::NotReady) => {
                    tracing::debug!(operation = "agent.watch", "node left ready state");
                }
                Err(error) => {
                    if let Some(count) = failures.record_at(std::time::Instant::now()) {
                        log_failure!(
                            WARN,
                            "agent.watch",
                            &error,
                            error.diagnostic_or("agent.watch"),
                            "node watch unavailable, reconnecting",
                            count = count
                        );
                    }
                }
            }
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = sleep(RETRY_DELAY) => {}
            }
        }
    }

    async fn synchronize(&self) -> Result<(Watch, View), AgentError> {
        timeout(BOOTSTRAP_TIMEOUT, async {
            let info = self.server.info().await?;
            let mut watch = Watch::new(self.server.watch().await?);
            let Event::Snapshot(snapshot) = watch.next().await? else {
                return Err(AgentError::State);
            };
            let mut view = View::try_new(&info, snapshot)?;
            loop {
                match watch.next().await? {
                    Event::Synced => return Ok((watch, view)),
                    event => {
                        view.apply(event)?;
                    }
                }
            }
        })
        .await?
    }

    async fn forward(&self, id: Uuid, mut rx: Receiver<View>, failures: &mut FailureCount) {
        while rx.has_changed().is_ok() {
            let report = rx.borrow_and_update().report();
            if let Err(error) = self.scheduler.report(id, report).await {
                record_failure(&error, id, failures);
                // Never replace a live view with an empty/truncated directory.
                // An oversized view may shrink on the next change.
                if matches!(
                    error,
                    AgentError::Encode(_) | AgentError::Status(http::PAYLOAD_TOO_LARGE)
                ) {
                    self.withdraw(id, failures).await;
                }
            }
            tokio::select! {
                changed = rx.changed() => if changed.is_err() { break },
                _ = sleep(HEARTBEAT_INTERVAL) => {}
            }
        }
        self.withdraw(id, failures).await;
    }

    async fn withdraw(&self, id: Uuid, failures: &mut FailureCount) {
        if let Err(error) = self.scheduler.report(id, NodeReport::Unavailable {}).await {
            record_failure(&error, id, failures);
        }
    }
}

fn record_failure(error: &AgentError, id: Uuid, failures: &mut FailureCount) {
    if let Some(count) = failures.record_at(std::time::Instant::now()) {
        log_failure!(
            WARN,
            "agent.report",
            error,
            error.diagnostic_or("agent.report"),
            "scheduler did not confirm the node report",
            instance_id = id.to_string(),
            count = count
        );
    }
}

async fn follow(mut watch: Watch, tx: Sender<View>) -> Result<(), AgentError> {
    loop {
        let event = watch.next().await?;
        let mut result = Ok(false);
        tx.send_if_modified(|view| {
            result = view.apply(event);
            matches!(result, Ok(true))
        });
        result?;
    }
}

#[cfg(test)]
mod tests;
