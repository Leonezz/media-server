//! PUBLISH freezes Largest Object before the transport has a request ID.
//! Keep the selected suffix on the offer until PUBLISH_OK. Both the ticket
//! and the established request own the same reader and subgroup cursors.
use super::*;

// Pending readers share a smaller, independent budget per peer. Reserving
// the live outbox here would let a slow offer disconnect an active sibling.
pub(in crate::session::objects) struct OfferBudget {
    pub(super) slots: Arc<Semaphore>,
    pub(super) bytes: Arc<Semaphore>,
}

impl OfferBudget {
    pub(in crate::session::objects) fn new() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(OUTBOX / 2)),
            bytes: Arc::new(Semaphore::new(OUTBOX_BYTES / 2)),
        }
    }
}

#[derive(Default)]
pub(super) struct Handoff(Vec<Reserved>);

struct Reserved {
    output: Live,
    _slot: OwnedSemaphorePermit,
    bytes: OwnedSemaphorePermit,
}

impl Handoff {
    fn hold(&mut self, peer: &Peer, output: Live) -> bool {
        let Ok(size) = u32::try_from(output.bytes()) else {
            return false;
        };
        let Ok(slot) = peer.offers.slots.clone().try_acquire_owned() else {
            return false;
        };
        let Ok(bytes) = peer.offers.bytes.clone().try_acquire_many_owned(size) else {
            return false;
        };
        self.0.push(Reserved {
            output,
            _slot: slot,
            bytes,
        });
        true
    }

    /// Commit the entire prefix or none of it. A partial transfer could
    /// expose a gap followed by a clean FIN when the next live object arrives.
    pub(super) fn deliver(self, peer: &Peer, id: RequestId) -> bool {
        if self.0.is_empty() {
            return true;
        }
        let Ok(slots) = peer.out.try_reserve_many(self.0.len()) else {
            return false;
        };
        let total: usize = self.0.iter().map(|entry| entry.bytes.num_permits()).sum();
        let Ok(total) = u32::try_from(total) else {
            return false;
        };
        let Ok(mut bytes) = peer.budget.clone().try_acquire_many_owned(total) else {
            return false;
        };
        for (slot, entry) in slots.zip(self.0) {
            let charge = bytes
                .split(entry.bytes.num_permits())
                .expect("reserved entire prefix");
            slot.send(Envelope {
                value: Action::Live(id, entry.output),
                expiry: None,
                _bytes: charge,
            });
        }
        true
    }
}

impl Router {
    /// One input can produce a RESET followed by a replacement object or FIN.
    /// Resolve filters, deadlines and predecessor continuity exactly once,
    /// regardless of whether the downstream has acknowledged its offer.
    pub(super) fn distribute(
        &mut self,
        name: &FullTrackName,
        source: Option<Key>,
        plan: impl Fn(&mut Reader, SubscriptionRange) -> [Option<Live>; 2],
    ) {
        let route = |target: SourceScope, reader: &mut Reader| {
            if reader.track != *name || source.is_some_and(|key| !target.includes(key)) {
                return true;
            }
            let range = match reader.phase {
                ReaderPhase::Waiting { .. } => return true,
                ReaderPhase::Offered { largest, .. } => {
                    SubscriptionRange::new(reader.settings.filter, largest)
                }
                ReaderPhase::Active(range) => range,
            };
            let Some(peer) = self.peers.get(&target.peer()) else {
                return false;
            };
            for output in plan(reader, range).into_iter().flatten() {
                if let ReaderPhase::Offered { handoff, .. } = &mut reader.phase {
                    if !handoff.hold(peer, output) {
                        return false;
                    }
                } else if let SourceScope::Subscriber(key) = target {
                    peer.send_until(Action::Live(key.id, output), None);
                }
            }
            true
        };

        for open in self.opening.values_mut() {
            if let Purpose::Offer { reader, .. } = &mut open.purpose
                && !route(SourceScope::External(open.peer), reader)
            {
                open.withdraw_offer(Reset::ExcessiveLoad);
            }
        }
        let mut overloaded = Vec::new();
        for (&key, reader) in &mut self.readers {
            if !route(SourceScope::Subscriber(key), reader) {
                overloaded.push(key);
            }
        }
        for key in overloaded {
            self.remove_reader(key, Done::ExcessiveLoad);
        }
    }
}
