use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    stream_center::CleanupTicket,
};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use tokio_util::sync::CancellationToken;

const ACTIVE: u8 = 0;
const CLOSING: u8 = 1;
const RELEASED: u8 = 2;
const FAILED: u8 = 3;
const DISCONNECTED: u8 = 4;

/// Read-only confirmation for an individual resource, independent of name reuse.
#[derive(Clone, Debug, Default)]
pub struct ResourceLifetime {
    state: Arc<AtomicU8>,
    released: CancellationToken,
}
impl ResourceLifetime {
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
        if self
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
                (s < RELEASED).then_some(state)
            })
            .is_ok()
        {
            self.released.cancel();
        }
    }
}

#[derive(Debug)]
pub(crate) struct ResourceOwner {
    // Drop the quota before notifying a waiter that may immediately resubscribe.
    _ticket: Arc<CleanupTicket>,
    completion: Completion,
}
impl ResourceOwner {
    pub(crate) fn new(lifetime: ResourceLifetime, ticket: Arc<CleanupTicket>) -> Self {
        Self {
            _ticket: ticket,
            completion: Completion {
                lifetime,
                failed: false,
            },
        }
    }
    pub(crate) fn fail(&mut self) {
        self.completion.failed = true;
    }
}

#[derive(Debug)]
struct Completion {
    lifetime: ResourceLifetime,
    failed: bool,
}
impl Drop for Completion {
    fn drop(&mut self) {
        self.lifetime
            .finish(!self.failed && !std::thread::panicking());
    }
}
