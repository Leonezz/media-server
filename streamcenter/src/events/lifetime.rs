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
            _ => Err(StreamCenterError::SourceFailed),
        }
    }
    pub(crate) fn begin_close(&self) {
        let _ = self
            .state
            .compare_exchange(ACTIVE, CLOSING, Ordering::AcqRel, Ordering::Relaxed);
    }
    pub(crate) fn finish(&self, ok: bool) {
        if self
            .state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
                (s < RELEASED).then_some(if ok { RELEASED } else { FAILED })
            })
            .is_ok()
        {
            self.released.cancel();
        }
    }
}

#[derive(Debug)]
pub(crate) struct ResourceOwner {
    pub lifetime: ResourceLifetime,
    pub _ticket: Arc<CleanupTicket>,
}
impl Drop for ResourceOwner {
    fn drop(&mut self) {
        self.lifetime.finish(!std::thread::panicking());
    }
}
