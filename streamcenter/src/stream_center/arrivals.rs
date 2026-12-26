//! Bounded interest in a local name. A notification carries no publication
//! identity or ownership. The registry always decides the actual binding.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use stream_types::StreamIdentifier;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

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

    pub(super) fn listen(self: &Arc<Self>, id: &StreamIdentifier) -> StreamCenterResult<Interest> {
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| StreamCenterError::Busy)?;
        let wake = self.register(&mut self.names.lock().unwrap(), id)?;
        Ok(Interest {
            owner: self.clone(),
            id: id.clone(),
            _slot: slot,
            wake,
        })
    }

    fn register(
        &self,
        names: &mut HashMap<StreamIdentifier, Entry>,
        id: &StreamIdentifier,
    ) -> StreamCenterResult<watch::Receiver<()>> {
        let entry = names.entry(id.clone()).or_insert_with(|| Entry {
            wake: watch::Sender::new(()),
            listeners: 0,
        });
        if entry.listeners >= self.per_name {
            return Err(StreamCenterError::Busy);
        }
        entry.listeners += 1;
        Ok(entry.wake.subscribe())
    }

    fn remove(names: &mut HashMap<StreamIdentifier, Entry>, id: &StreamIdentifier) {
        let entry = names.get_mut(id).expect("live interest owns an entry");
        entry.listeners -= 1;
        if entry.listeners == 0 {
            names.remove(id);
        }
    }

    pub(super) fn published(&self, id: &StreamIdentifier) {
        let wake = self.names.lock().unwrap().get(id).map(|e| e.wake.clone());
        if let Some(wake) = wake {
            wake.send_replace(());
        }
    }
}

pub(super) struct Interest {
    owner: Arc<Arrivals>,
    id: StreamIdentifier,
    _slot: OwnedSemaphorePermit,
    pub(super) wake: watch::Receiver<()>,
}

impl Interest {
    pub(super) fn retarget(&mut self, id: &StreamIdentifier) -> StreamCenterResult<()> {
        if id != &self.id {
            let mut names = self.owner.names.lock().unwrap();
            let wake = self.owner.register(&mut names, id)?;
            Arrivals::remove(&mut names, &self.id);
            self.id = id.clone();
            self.wake = wake;
        }
        Ok(())
    }
}

impl Drop for Interest {
    fn drop(&mut self) {
        Arrivals::remove(&mut self.owner.names.lock().unwrap(), &self.id);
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
        let mut interest = names.listen(&first).unwrap();
        assert!(matches!(names.listen(&first), Err(StreamCenterError::Busy)));
        let second = names.listen(&other).unwrap();
        let third = StreamIdentifier::new("a".into(), "third".into()).unwrap();
        assert!(matches!(names.listen(&third), Err(StreamCenterError::Busy)));
        assert!(matches!(
            interest.retarget(&other),
            Err(StreamCenterError::Busy)
        ));
        names.published(&first);
        names.published(&first);
        assert!(interest.wake.has_changed().unwrap());
        interest.wake.mark_unchanged();
        assert!(!second.wake.has_changed().unwrap());
        interest.retarget(&third).unwrap();
        assert_eq!(names.slots.available_permits(), 0);
        assert!(!names.names.lock().unwrap().contains_key(&first));
        names.published(&first);
        assert!(!interest.wake.has_changed().unwrap());
        names.published(&third);
        assert!(interest.wake.has_changed().unwrap());
        drop((interest, second));
        assert!(names.names.lock().unwrap().is_empty());
        assert_eq!(names.slots.available_permits(), 2);
    }
}
