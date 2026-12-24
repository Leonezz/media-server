//! Bounded interest in a local name. A notification carries no publication
//! identity or ownership. The registry always decides the actual binding.
use std::{collections::HashMap, sync::Mutex};

use stream_types::StreamIdentifier;
use tokio::sync::{Semaphore, SemaphorePermit, watch};

use super::CenterLimits;
use crate::errors::{StreamCenterError, StreamCenterResult};

#[derive(Debug)]
struct Entry {
    wake: watch::Sender<()>,
    listeners: usize,
}

#[derive(Debug)]
pub(crate) struct Arrivals {
    names: Mutex<HashMap<StreamIdentifier, Entry>>,
    slots: Semaphore,
    per_name: usize,
}

impl Arrivals {
    pub(super) fn new(limits: CenterLimits) -> Self {
        Self {
            names: Mutex::default(),
            slots: Semaphore::new(limits.subscriptions),
            per_name: limits.subscriptions_per_source,
        }
    }

    pub(super) fn listen<'a>(
        &'a self,
        id: &'a StreamIdentifier,
    ) -> StreamCenterResult<Interest<'a>> {
        let slot = self
            .slots
            .try_acquire()
            .map_err(|_| StreamCenterError::Busy)?;
        let mut names = self.names.lock().unwrap();
        let entry = names.entry(id.clone()).or_insert_with(|| Entry {
            wake: watch::Sender::new(()),
            listeners: 0,
        });
        if entry.listeners >= self.per_name {
            return Err(StreamCenterError::Busy);
        }
        entry.listeners += 1;
        Ok(Interest {
            owner: self,
            id,
            _slot: slot,
            wake: entry.wake.subscribe(),
        })
    }

    pub(super) fn published(&self, id: &StreamIdentifier) {
        let wake = self.names.lock().unwrap().get(id).map(|e| e.wake.clone());
        if let Some(wake) = wake {
            wake.send_replace(());
        }
    }
}

pub(super) struct Interest<'a> {
    owner: &'a Arrivals,
    id: &'a StreamIdentifier,
    _slot: SemaphorePermit<'a>,
    pub(super) wake: watch::Receiver<()>,
}

impl Drop for Interest<'_> {
    fn drop(&mut self) {
        let mut names = self.owner.names.lock().unwrap();
        let entry = names.get_mut(self.id).expect("live interest owns an entry");
        entry.listeners -= 1;
        if entry.listeners == 0 {
            names.remove(self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakeups_are_per_name_coalesced_and_reclaimed_on_drop() {
        let names = Arrivals::new(CenterLimits {
            subscriptions: 2,
            subscriptions_per_source: 1,
            ..Default::default()
        });
        let first = StreamIdentifier::new("a".into(), "first".into()).unwrap();
        let other = StreamIdentifier::new("a".into(), "other".into()).unwrap();
        let mut interest = names.listen(&first).unwrap();
        assert!(matches!(names.listen(&first), Err(StreamCenterError::Busy)));
        let second = names.listen(&other).unwrap();
        let third = StreamIdentifier::new("a".into(), "third".into()).unwrap();
        assert!(matches!(names.listen(&third), Err(StreamCenterError::Busy)));
        names.published(&first);
        names.published(&first);
        assert!(interest.wake.has_changed().unwrap());
        interest.wake.mark_unchanged();
        assert!(!second.wake.has_changed().unwrap());
        drop((interest, second));
        assert!(names.names.lock().unwrap().is_empty());
        assert_eq!(names.slots.available_permits(), 2);
    }
}
