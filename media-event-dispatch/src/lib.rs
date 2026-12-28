//! Direct, nonblocking delivery of committed media facts.
//!
//! The host registers each consumer's own bounded channel once. A consumer
//! owns any buffering, replay, cursor, retry and snapshot reconciliation.
//! No background tasks run here. Dropping the receiver disconnects a route.
//!
//! ```
//! use media_event_dispatch::Dispatch;
//! use media_events::{EventKind, ServerState, StateRevision};
//! let (tx, mut inbox) = tokio::sync::mpsc::channel(8);
//! let mut dispatch = Dispatch::new();
//! let loss = dispatch.register([EventKind::Server], tx);
//! let events = dispatch.into_reporter();
//! let mut revision = StateRevision::default();
//! events.commit(&mut revision).server(ServerState::Ready);
//! assert_eq!(inbox.try_recv().unwrap().kind(), EventKind::Server);
//! assert_eq!(loss.pending(), 0);
//! ```

use std::{
    cell::LazyCell,
    collections::{HashMap, HashSet},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use media_events::{EventKind, MediaEvent};
use tokio::sync::{Notify, broadcast, mpsc};

mod reporter;
mod state;

pub use reporter::Commit;
pub use state::{StateReader, StateWriter};

type Inbox = mpsc::Sender<Arc<MediaEvent>>;

#[derive(Clone)]
struct Target {
    inbox: Inbox,
    loss: Arc<Loss>,
}

#[derive(Default)]
struct Loss {
    dropped: AtomicU64,
    wake: Notify,
}

impl Loss {
    fn record(&self) {
        let previous = self
            .dropped
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1));
        if previous == Ok(0) {
            self.wake.notify_one();
        }
    }
}

/// One independent loss signal per registration. It remains observable even
/// when the missing event is the final event and the inbox is still full.
/// A stateful consumer should discard stale deltas, reconcile with its owner
/// and check for further loss during reconciliation.
#[must_use = "keep this signal to detect gaps in the subscriber's view"]
pub struct DeliveryLoss(Arc<Loss>);

impl DeliveryLoss {
    /// Number of full-inbox drops since the last acknowledgement, saturating at u64::MAX.
    pub fn pending(&self) -> u64 {
        self.0.dropped.load(Ordering::Relaxed)
    }

    /// Acknowledge all loss so far, without clearing a concurrent later drop.
    pub fn take(&mut self) -> u64 {
        self.0.dropped.swap(0, Ordering::Relaxed)
    }

    /// Wait for a gap. Cancellation-safe and sticky until [Self::take].
    /// Select alongside the inbox, which signals end-of-stream on shutdown.
    pub async fn wait(&mut self) {
        while self.pending() == 0 {
            self.0.wake.notified().await;
        }
    }
}

/// Mutable only while wiring a server. Registrations never change on a producer.
#[derive(Clone, Default)]
pub struct Dispatch {
    routes: HashMap<EventKind, Vec<Target>>,
    live: Vec<broadcast::Sender<Arc<MediaEvent>>>,
}

impl Dispatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a subscriber-owned, bounded inbox. Duplicate kinds within one
    /// registration still deliver at most one copy per event.
    pub fn register(
        &mut self,
        kinds: impl IntoIterator<Item = EventKind>,
        inbox: Inbox,
    ) -> DeliveryLoss {
        let loss = Arc::new(Loss::default());
        for kind in kinds.into_iter().collect::<HashSet<_>>() {
            self.routes.entry(kind).or_default().push(Target {
                inbox: inbox.clone(),
                loss: loss.clone(),
            });
        }
        DeliveryLoss(loss)
    }

    pub fn into_reporter(self) -> Reporter {
        Reporter((!self.routes.is_empty()).then(|| Arc::new(self)))
    }

    fn send(&self, kind: EventKind, build: impl FnOnce() -> MediaEvent) {
        let event = LazyCell::new(|| {
            let event = build();
            debug_assert_eq!(event.kind(), kind);
            Arc::new(event)
        });
        for target in self.routes.get(&kind).into_iter().flatten() {
            match target.inbox.try_reserve() {
                Ok(slot) => slot.send(Arc::clone(&event)),
                Err(mpsc::error::TrySendError::Full(_)) => target.loss.record(),
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
        for inbox in &self.live {
            if inbox.receiver_count() != 0 {
                // The final reader may leave between the check and send.
                let _ = inbox.send(Arc::clone(&event));
            }
        }
    }
}

/// Cloneable producer handle. The default is disabled. Calls never wait for
/// capacity, invoke a consumer callback or change the reported operation's result.
/// Calls from one owner are delivered in order, subject to explicit loss.
#[derive(Clone, Default)]
pub struct Reporter(Option<Arc<Dispatch>>);

impl Reporter {
    /// Attach a consumer-owned live feed for all event kinds before handing
    /// this reporter to producers. Existing clones keep their original routes.
    /// Each reader starts at subscription and must reconcile on `Lagged`.
    /// No events are built for a feed with no readers.
    pub fn attach_live(&mut self, inbox: broadcast::Sender<Arc<MediaEvent>>) {
        let dispatch = self.0.get_or_insert_with(Arc::default);
        Arc::make_mut(dispatch).live.push(inbox);
    }

    fn send(&self, kind: EventKind, build: impl FnOnce() -> MediaEvent) {
        if let Some(dispatch) = &self.0 {
            dispatch.send(kind, build);
        }
    }
}

impl fmt::Debug for Reporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reporter")
            .field("enabled", &self.0.is_some())
            .finish()
    }
}

#[cfg(test)]
mod tests;
