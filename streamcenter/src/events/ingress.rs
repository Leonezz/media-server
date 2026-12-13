//! Admission is atomic from the caller's perspective: keep the frame while
//! waiting and commit synchronously once both a slot and bytes are reserved.
use super::{Publication, PublishError};
use media_core::MediaFrame;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc};

const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct IngressFrame {
    pub frame: MediaFrame,
    _budget: OwnedSemaphorePermit,
}
#[derive(Debug)]
pub(crate) struct IngressSender {
    inner: mpsc::Sender<IngressFrame>,
    bytes: Arc<Semaphore>,
}
impl IngressSender {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<IngressFrame>) {
        let (inner, rx) = mpsc::channel(256);
        (
            Self {
                inner,
                bytes: Arc::new(Semaphore::new(MAX_BYTES)),
            },
            rx,
        )
    }
    pub(super) fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ReserveError {
    #[error("publication is closed")]
    Closed,
    #[error("frame exceeds the ingress budget")]
    FrameTooLarge,
}
#[must_use = "commit the frame or release the reservation before waiting again"]
pub struct PublicationPermit<'a> {
    slot: mpsc::Permit<'a, IngressFrame>,
    bytes: OwnedSemaphorePermit,
}
impl PublicationPermit<'_> {
    pub fn send(self, frame: MediaFrame) -> Result<(), PublishError> {
        if frame.retained_bytes() > self.bytes.num_permits() {
            return Err(PublishError::FrameTooLarge(Box::new(frame)));
        }
        self.slot.send(IngressFrame {
            frame,
            _budget: self.bytes,
        });
        Ok(())
    }
}

impl Publication {
    pub async fn reserve(&self, frame: &MediaFrame) -> Result<PublicationPermit<'_>, ReserveError> {
        let size = frame.retained_bytes();
        if size > MAX_BYTES {
            return Err(ReserveError::FrameTooLarge);
        }
        let bytes = self
            .frames
            .bytes
            .clone()
            .acquire_many_owned(size as u32)
            .await
            .map_err(|_| ReserveError::Closed)?;
        let slot = self
            .frames
            .inner
            .reserve()
            .await
            .map_err(|_| ReserveError::Closed)?;
        Ok(PublicationPermit { slot, bytes })
    }
    pub async fn send(&self, frame: MediaFrame) -> Result<(), PublishError> {
        match self.reserve(&frame).await {
            Ok(permit) => permit.send(frame),
            Err(ReserveError::FrameTooLarge) => Err(PublishError::FrameTooLarge(Box::new(frame))),
            Err(ReserveError::Closed) => Err(PublishError::Closed(Box::new(frame))),
        }
    }
    pub fn try_send(&self, frame: MediaFrame) -> Result<(), PublishError> {
        let size = frame.retained_bytes();
        if size > MAX_BYTES {
            return Err(PublishError::FrameTooLarge(Box::new(frame)));
        }
        if self.frames.is_closed() {
            return Err(PublishError::Closed(Box::new(frame)));
        }
        let bytes = match self
            .frames
            .bytes
            .clone()
            .try_acquire_many_owned(size as u32)
        {
            Ok(b) => b,
            Err(TryAcquireError::NoPermits) => return Err(PublishError::Full(Box::new(frame))),
            Err(TryAcquireError::Closed) => return Err(PublishError::Closed(Box::new(frame))),
        };
        self.frames
            .inner
            .try_send(IngressFrame {
                frame,
                _budget: bytes,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(f) => PublishError::Full(Box::new(f.frame)),
                mpsc::error::TrySendError::Closed(f) => PublishError::Closed(Box::new(f.frame)),
            })
    }
}
