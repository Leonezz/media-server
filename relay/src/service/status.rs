//! The registry owns a revision before launch and after join. In between,
//! exactly one worker writes it. Project the committed change at that write,
//! since a latest-value watch can coalesce multiple lifecycle transitions.

use std::sync::Arc;

use media_event_dispatch::Reporter;
use media_events::relay::{Direction, Job, State};
use tokio::sync::watch;
use uuid::Uuid;

use super::JobStatus;
use crate::Transfer;

pub(crate) struct StatusWriter {
    pub(super) identity: Job,
    events: Reporter,
    view: watch::Sender<JobStatus>,
}

impl StatusWriter {
    pub(super) fn new(id: String, transfer: &Transfer, events: Reporter) -> Arc<Self> {
        let (direction, protocol) = match transfer {
            Transfer::Pull(pull) => (Direction::Pull, pull.protocol()),
            Transfer::Push(push) => (Direction::Push, push.protocol()),
        };
        Arc::new(Self {
            identity: Job {
                id,
                revision: Uuid::now_v7(),
                local: transfer.local().clone(),
                direction,
                protocol,
            },
            events,
            view: watch::Sender::new(JobStatus::default()),
        })
    }

    pub(crate) fn revision(&self) -> Uuid {
        self.identity.revision
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<JobStatus> {
        self.view.subscribe()
    }

    pub(super) fn launched(&self) {
        self.events.relay_changed(&self.identity, State::default());
    }

    pub(super) fn removed(&self) {
        self.events
            .relay_removed(&self.identity.id, self.identity.revision);
    }

    pub(crate) fn update(&self, update: impl FnOnce(&mut JobStatus)) {
        let mut changed = None;
        self.view.send_modify(|view| {
            let before = project(view);
            update(view);
            let after = project(view);
            if before != after {
                changed = Some(after);
            }
        });
        // No watch write lock while reserving subscriber slots or waking readers.
        if let Some(state) = changed {
            self.events.relay_changed(&self.identity, state);
        }
    }
}

fn project(status: &JobStatus) -> State {
    State {
        phase: status.phase,
        session_id: status.session_id,
        publication: status.publication,
        last_error: status.last_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JobPhase, Pull, session::Attempt};
    use media_event_dispatch::Dispatch;
    use media_events::{EventKind, MediaEvent};
    use stream_types::{PublicationId, StreamIdentifier};
    use tokio::{
        sync::mpsc,
        time::{Duration, advance},
    };

    #[tokio::test(start_paused = true)]
    async fn binding_changes_emit_once_and_retries_reuse_the_job_identity() {
        let mut dispatch = Dispatch::new();
        let (tx, mut inbox) = mpsc::channel(16);
        let loss = dispatch.register([EventKind::Relay], tx);
        let local = StreamIdentifier::new("live".into(), "copy".into()).unwrap();
        let transfer = Transfer::Pull(
            Pull::try_new("rtmp://localhost/live/private?token=secret", local).unwrap(),
        );
        let status = StatusWriter::new("edge".into(), &transfer, dispatch.into_reporter());
        let monitor = status.subscribe();
        status.launched();
        let mut first = Attempt::monitored(&status);
        first.connecting();
        first.claiming();
        let publication = PublicationId::from(Uuid::now_v7());
        first.bound(publication, None);
        first.accepted();
        advance(Duration::from_secs(2)).await;
        first.accepted();
        assert_eq!(monitor.borrow().samples, 2);
        status.update(|s| {
            s.phase = JobPhase::Backoff;
            s.last_error = Some("relay.interrupted");
        });
        let mut next = Attempt::monitored(&status);
        next.connecting();
        assert_ne!(first.id, next.id);

        let mut changes = Vec::new();
        while let Ok(event) = inbox.try_recv() {
            let MediaEvent::RelayChanged { job, state } = &*event else {
                panic!("unexpected removal");
            };
            assert_eq!(job, &status.identity);
            let safe = format!("{event:?}");
            for private in ["rtmp://", "private", "token", "secret"] {
                assert!(!safe.contains(private));
            }
            changes.push((state.phase, state.session_id, state.publication));
        }
        use JobPhase::*;
        assert_eq!(
            changes,
            [
                (Pending, None, None),
                (Waiting, None, None),
                (Connecting, Some(first.id), None),
                (Connecting, Some(first.id), Some(publication)),
                (Delivering, Some(first.id), Some(publication)),
                (Backoff, Some(first.id), Some(publication)),
                (Waiting, None, None),
                (Connecting, Some(next.id), None),
            ]
        );
        assert_eq!(loss.pending(), 0);
    }
}
