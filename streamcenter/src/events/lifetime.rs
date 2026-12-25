use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    stream_center::CleanupTicket,
};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use tokio_util::sync::{CancellationToken, DropGuard};

const ACTIVE: u8 = 0;
const CLOSING: u8 = 1;
const RELEASED: u8 = 2;
const FAILED: u8 = 3;
const DISCONNECTED: u8 = 4;

/// Read-only confirmation for an individual resource, independent of name reuse.
#[derive(Clone, Debug)]
pub struct ResourceLifetime {
    state: Arc<AtomicU8>,
    released: CancellationToken,
}
impl ResourceLifetime {
    // The owner records the outcome before releasing its ticket. The last
    // outstanding copy, possibly still queued, wakes waiters after quota drop.
    pub(crate) fn pending() -> (Self, DropGuard) {
        let released = CancellationToken::new();
        let guard = released.clone().drop_guard();
        (
            Self {
                state: Arc::new(AtomicU8::new(ACTIVE)),
                released,
            },
            guard,
        )
    }

    pub fn is_active(&self) -> bool {
        self.state.load(Ordering::Acquire) == ACTIVE
    }
    pub async fn released(&self) -> StreamCenterResult<()> {
        self.released.cancelled().await;
        match self.state.load(Ordering::Acquire) {
            RELEASED => Ok(()),
            DISCONNECTED => Err(StreamCenterError::Closed),
            _ => Err(StreamCenterError::SourceFailed),
        }
    }
    pub(crate) fn begin_close(&self) {
        let _ = self
            .state
            .compare_exchange(ACTIVE, CLOSING, Ordering::AcqRel, Ordering::Relaxed);
    }
    pub(crate) fn finish(&self, ok: bool) {
        self.complete(if ok { RELEASED } else { FAILED });
    }
    pub(crate) fn disconnected(&self) {
        self.complete(DISCONNECTED);
    }
    fn complete(&self, state: u8) {
        // The registry or source is the unique terminal writer. A concurrent
        // close can only move ACTIVE to CLOSING, never replace this outcome.
        self.state.store(state, Ordering::Release);
    }
}

#[derive(Debug)]
pub(crate) struct ResourceOwner {
    ticket: Arc<CleanupTicket>,
    failed: bool,
}
impl ResourceOwner {
    pub(crate) fn new(ticket: Arc<CleanupTicket>) -> Self {
        Self {
            ticket,
            failed: false,
        }
    }
    pub(crate) fn fail(&mut self) {
        self.failed = true;
    }
}

impl Drop for ResourceOwner {
    fn drop(&mut self) {
        self.ticket
            .lifetime
            .finish(!self.failed && !std::thread::panicking());
    }
}
