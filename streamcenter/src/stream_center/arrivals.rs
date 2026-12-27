//! Bounded interest in local names. A notification carries no publication
//! identity or ownership. The registry always decides the actual binding.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use stream_types::{MAX_STREAM_SEGMENT_BYTES, StreamIdentifier, validate_segment};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use super::{CenterLimits, StreamCenterHandle};
use crate::errors::{StreamCenterError, StreamCenterResult};

/// Match whole, case-sensitive path components, never string prefixes.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum PublicationSelector {
    All,
    App(String),
    Exact(StreamIdentifier),
}

impl PublicationSelector {
    pub(super) fn bounded(&self) -> bool {
        match self {
            Self::All => true,
            Self::App(app) => {
                app.len() <= MAX_STREAM_SEGMENT_BYTES && validate_segment(app).is_ok()
            }
            Self::Exact(id) => StreamCenterHandle::accepts_identifier(id),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Trigger<'a> {
    Arrival(&'a StreamIdentifier),
    Changes(&'a PublicationSelector),
}

impl Trigger<'_> {
    fn selector(self) -> StreamCenterResult<PublicationSelector> {
        match self {
            Self::Arrival(id) if StreamCenterHandle::accepts_identifier(id) => {
                Ok(PublicationSelector::Exact(id.clone()))
            }
            Self::Changes(selector) if selector.bounded() => Ok(selector.clone()),
            _ => Err(StreamCenterError::RequestTooLarge),
        }
    }

    fn subscribe(self, entry: &Entry) -> watch::Receiver<()> {
        match self {
            Self::Arrival(_) => entry.arrivals.subscribe(),
            Self::Changes(_) => entry.changes.subscribe(),
        }
    }
}

pub(super) enum MembershipChange {
    Published,
    Withdrawn,
}

#[derive(Debug)]
struct Entry {
    // Arrival-only waiters and discovery share the same per-name quota.
    arrivals: watch::Sender<()>,
    changes: watch::Sender<()>,
    listeners: usize,
}

#[derive(Debug)]
pub(crate) struct Arrivals {
    names: Mutex<HashMap<PublicationSelector, Entry>>,
    slots: Arc<Semaphore>,
    per_name: usize,
}

impl Arrivals {
    pub(super) fn new(limits: CenterLimits) -> Self {
        Self {
            names: Mutex::default(),
            slots: Arc::new(Semaphore::new(limits.subscriptions)),
            per_name: limits.subscriptions_per_source,
        }
    }

    pub(super) fn listen(self: &Arc<Self>, trigger: Trigger<'_>) -> StreamCenterResult<Interest> {
        let selector = trigger.selector()?;
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| StreamCenterError::Busy)?;
        let wake = self.register(&mut self.names.lock().unwrap(), &selector, trigger)?;
        Ok(Interest {
            owner: self.clone(),
            selector,
            _slot: slot,
            wake,
        })
    }

    fn register(
        &self,
        names: &mut HashMap<PublicationSelector, Entry>,
        selector: &PublicationSelector,
        trigger: Trigger<'_>,
    ) -> StreamCenterResult<watch::Receiver<()>> {
        let entry = names.entry(selector.clone()).or_insert_with(|| Entry {
            arrivals: watch::Sender::new(()),
            changes: watch::Sender::new(()),
            listeners: 0,
        });
        if entry.listeners >= self.per_name {
            return Err(StreamCenterError::Busy);
        }
        entry.listeners += 1;
        Ok(trigger.subscribe(entry))
    }

    fn remove(names: &mut HashMap<PublicationSelector, Entry>, selector: &PublicationSelector) {
        let entry = names
            .get_mut(selector)
            .expect("live interest owns an entry");
        entry.listeners -= 1;
        if entry.listeners == 0 {
            names.remove(selector);
        }
    }

    pub(super) fn notify(&self, id: &StreamIdentifier, change: MembershipChange) {
        // Three indexed lookups regardless of the number of registered names.
        // Run wakers only after releasing the registration lock.
        let wakes = {
            let names = self.names.lock().unwrap();
            if names.is_empty() {
                return;
            }
            let exact = names.get(&PublicationSelector::Exact(id.clone()));
            let app = names.get(&PublicationSelector::App(id.app().to_owned()));
            let all = names.get(&PublicationSelector::All);
            [
                match change {
                    MembershipChange::Published => exact.map(|e| e.arrivals.clone()),
                    MembershipChange::Withdrawn => None,
                },
                exact.map(|e| e.changes.clone()),
                app.map(|e| e.changes.clone()),
                all.map(|e| e.changes.clone()),
            ]
        };
        for wake in wakes.into_iter().flatten() {
            wake.send_replace(());
        }
    }
}

pub(super) struct Interest {
    owner: Arc<Arrivals>,
    selector: PublicationSelector,
    _slot: OwnedSemaphorePermit,
    pub(super) wake: watch::Receiver<()>,
}

impl Interest {
    pub(super) fn retarget(&mut self, trigger: Trigger<'_>) -> StreamCenterResult<()> {
        let selector = trigger.selector()?;
        let mut names = self.owner.names.lock().unwrap();
        self.wake = if selector == self.selector {
            // Switching between arrival-only and membership notifications on
            // the same name must also succeed at the per-name limit.
            trigger.subscribe(&names[&selector])
        } else {
            let wake = self.owner.register(&mut names, &selector, trigger)?;
            Arrivals::remove(&mut names, &self.selector);
            self.selector = selector;
            wake
        };
        Ok(())
    }
}

impl Drop for Interest {
    fn drop(&mut self) {
        Arrivals::remove(&mut self.owner.names.lock().unwrap(), &self.selector);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakeups_are_per_name_coalesced_and_reclaimed_on_drop() {
        let names = Arc::new(Arrivals::new(CenterLimits {
            subscriptions: 2,
            subscriptions_per_source: 1,
            ..Default::default()
        }));
        let first = StreamIdentifier::new("a".into(), "first".into()).unwrap();
        let other = StreamIdentifier::new("a".into(), "other".into()).unwrap();
        let mut interest = names.listen(Trigger::Arrival(&first)).unwrap();
        assert!(matches!(
            names.listen(Trigger::Arrival(&first)),
            Err(StreamCenterError::Busy)
        ));
        let second = names.listen(Trigger::Arrival(&other)).unwrap();
        let third = StreamIdentifier::new("a".into(), "third".into()).unwrap();
        assert!(matches!(
            names.listen(Trigger::Arrival(&third)),
            Err(StreamCenterError::Busy)
        ));
        assert!(matches!(
            interest.retarget(Trigger::Arrival(&other)),
            Err(StreamCenterError::Busy)
        ));
        names.notify(&first, MembershipChange::Published);
        names.notify(&first, MembershipChange::Published);
        assert!(interest.wake.has_changed().unwrap());
        interest.wake.mark_unchanged();
        assert!(!second.wake.has_changed().unwrap());
        interest.retarget(Trigger::Arrival(&third)).unwrap();
        assert_eq!(names.slots.available_permits(), 0);
        assert!(
            !names
                .names
                .lock()
                .unwrap()
                .contains_key(&PublicationSelector::Exact(first.clone()))
        );
        names.notify(&first, MembershipChange::Published);
        assert!(!interest.wake.has_changed().unwrap());
        names.notify(&third, MembershipChange::Published);
        assert!(interest.wake.has_changed().unwrap());
        drop((interest, second));
        assert!(names.names.lock().unwrap().is_empty());
        assert_eq!(names.slots.available_permits(), 2);
    }
}
