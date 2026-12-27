//! The registry owns a revision before launch and after join. In between,
//! exactly one worker writes it. Project the committed change at that write,
//! since a latest-value watch can coalesce multiple lifecycle transitions.

use std::sync::Arc;

use media_event_dispatch::{Reporter, StateReader, StateWriter};
use media_events::{
    StateRevision,
    relay::{Direction, Job, State},
};
use uuid::Uuid;

use super::JobStatus;
use crate::Transfer;

pub(crate) struct StatusWriter {
    pub(super) identity: Job,
    view: StateWriter<JobStatus>,
}

impl StatusWriter {
    pub(super) fn new(
        id: String,
        transfer: &Transfer,
        admitted_at: StateRevision,
        events: Reporter,
    ) -> Arc<Self> {
        let (direction, protocol) = match transfer {
            Transfer::Pull(pull) => (Direction::Pull, pull.protocol()),
            Transfer::Push(push) => (Direction::Push, push.protocol()),
        };
        Arc::new(Self {
            identity: Job {
                admitted_at,
                id,
                revision: Uuid::now_v7(),
                local: transfer.local().clone(),
                direction,
                protocol,
            },
            view: StateWriter::new(JobStatus::default(), events),
        })
    }

    pub(crate) fn revision(&self) -> Uuid {
        self.identity.revision
    }

    pub(super) fn subscribe(&self) -> StateReader<JobStatus> {
        self.view.reader()
    }

    pub(super) fn launched(&self) {
        self.view.commit(
            |view| project(view),
            |commit, state| commit.relay_changed(&self.identity, state),
        );
    }

    pub(crate) fn update(&self, update: impl FnOnce(&mut JobStatus)) {
        self.view.update(
            |view| {
                let before = project(view);
                update(view);
                let after = project(view);
                (before != after).then_some(after)
            },
            |commit, state| commit.relay_changed(&self.identity, state),
        );
    }
}

pub(super) fn project(status: &JobStatus) -> State {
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
        let status = StatusWriter::new(
            "edge".into(),
            &transfer,
            StateRevision::default(),
            dispatch.into_reporter(),
        );
        let monitor = status.subscribe();
        status.launched();
        let mut first = Attempt::monitored(&status);
        first.connecting();
        first.claiming();
        let publication = PublicationId::from(Uuid::now_v7());
        first.bound(publication, None);
        first.accepted();
        let delivering = monitor.snapshot().revision;
        advance(Duration::from_secs(2)).await;
        first.accepted();
        assert_eq!(monitor.snapshot().value.samples, 2);
        assert_eq!(monitor.snapshot().revision, delivering);
        status.update(|s| {
            s.phase = JobPhase::Backoff;
            s.last_error = Some("relay.interrupted");
        });
        let mut next = Attempt::monitored(&status);
        next.connecting();
        assert_ne!(first.id, next.id);

        let mut changes = Vec::new();
        while let Ok(event) = inbox.try_recv() {
            let MediaEvent::RelayChanged {
                job,
                state,
                state_revision,
            } = &*event
            else {
                panic!("unexpected removal");
            };
            assert_eq!(job, &status.identity);
            assert_eq!(state_revision.0, changes.len() as u64 + 1);
            let safe = format!("{event:?}");
            for private in ["rtmp://", "private", "token", "secret"] {
                assert!(!safe.contains(private));
            }
            changes.push((state.phase, state.session_id, state.publication));
        }
        assert_eq!(monitor.snapshot().revision.0, changes.len() as u64);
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
