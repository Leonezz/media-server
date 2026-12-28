//! One owner, one latest value. No replay buffer or consumer code on the
//! producer path. Revisions and events only describe the public projection.
use media_events::{StateRevision, Versioned};
use tokio::sync::watch;

use crate::{Commit, Reporter};

/// For an owner whose state must be readable from another task. Updates are
/// synchronous and must be serialized by that owner, including notification.
/// No sender or mutable view is exposed to readers.
#[derive(Debug)]
pub struct StateWriter<T> {
    view: watch::Sender<Versioned<T>>,
    events: Reporter,
}

impl<T> StateWriter<T> {
    pub fn new(initial: T, events: Reporter) -> Self {
        Self {
            view: watch::Sender::new(Versioned {
                revision: Default::default(),
                value: initial,
            }),
            events,
        }
    }

    pub fn reader(&self) -> StateReader<T> {
        StateReader(self.view.subscribe())
    }

    /// Sample the position while producing another view in the owner loop.
    pub fn revision(&self) -> StateRevision {
        self.view.borrow().revision
    }

    /// Commit a known transition and report from the same post-change value.
    pub fn commit<C>(&self, apply: impl FnOnce(&mut T) -> C, report: impl FnOnce(Commit<'_>, C)) {
        self.update(|state| Some(apply(state)), report);
    }

    /// Apply a change under the latest-value lock. Return Some only for a
    /// public transition. Private updates (e.g. sample counters) still wake
    /// local waiters but neither advance the revision nor emit a fact.
    /// Report after releasing the lock, before the next owner operation.
    pub fn update<C>(
        &self,
        apply: impl FnOnce(&mut T) -> Option<C>,
        report: impl FnOnce(Commit<'_>, C),
    ) {
        let mut change = None;
        self.view.send_modify(|view| {
            if let Some(delta) = apply(&mut view.value) {
                change = Some((self.events.commit(&mut view.revision), delta));
            }
        });
        if let Some((commit, delta)) = change {
            report(commit, delta);
        }
    }
}

/// Owned reads prevent callers from holding a watch guard across an await.
/// A closed owner leaves the last value readable, but cannot signal new state.
#[derive(Debug, Clone)]
pub struct StateReader<T>(watch::Receiver<Versioned<T>>);

impl<T: Clone> StateReader<T> {
    pub fn snapshot(&self) -> Versioned<T> {
        self.0.borrow().clone()
    }

    pub fn snapshot_and_update(&mut self) -> Versioned<T> {
        self.0.borrow_and_update().clone()
    }

    pub fn has_changed(&self) -> Result<bool, watch::error::RecvError> {
        self.0.has_changed()
    }

    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.0.changed().await
    }
}
