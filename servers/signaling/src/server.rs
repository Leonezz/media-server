//! Only a dispatcher owns the receiving half. Each operation has its own typed reply.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    time::Instant,
};

use crate::*;

pub(crate) struct Lease {
    pub(crate) _slot: OwnedSemaphorePermit,
    pub(crate) _bytes: OwnedSemaphorePermit,
}

pub struct Call<R, T> {
    pub request: R,
    pub responder: Responder<T>,
}

pub struct Responder<T> {
    pub(crate) request_span: tracing::Span,
    pub(crate) tx: oneshot::Sender<Result<T, WebRtcSignalingError>>,
    pub(crate) deadline: Instant,
    pub(crate) decided: Arc<AtomicBool>,
    pub(crate) _lease: Lease,
    pub(crate) replies: Arc<Semaphore>,
}

impl<T> Responder<T> {
    /// The command may be polled on another task, after the caller yielded.
    pub fn request_span(&self) -> tracing::Span {
        self.request_span.clone()
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn is_closed(&self) -> bool {
        Instant::now() >= self.deadline || self.tx.is_closed()
    }

    /// Call immediately before the first irreversible operation. A caller
    /// that timed out while queued wins this race and prevents the mutation.
    pub fn begin_mutation(&self) -> bool {
        !self.is_closed() && !self.decided.swap(true, Ordering::AcqRel)
    }

    pub async fn closed(&mut self) {
        self.tx.closed().await;
    }

    pub fn send(
        self,
        result: Result<T, WebRtcSignalingError>,
    ) -> Result<(), Result<T, WebRtcSignalingError>> {
        self.tx.send(result)
    }
}

impl<T: Send> Responder<OpenHandoff<T>> {
    pub async fn offer(
        self,
        value: T,
        bytes: usize,
        valid: impl Fn() -> bool + Send + Sync + 'static,
        revoked: impl Future<Output = ()> + Send,
    ) -> bool {
        crate::handoff::deliver(
            value,
            bytes,
            self.tx,
            self.replies,
            self.deadline,
            valid,
            revoked,
        )
        .await
    }
}

pub enum Command {
    Publish(Call<WhipPublishRequest, OpenHandoff<WhipPublishResponse>>),
    Play(Call<WhepPlayRequest, OpenHandoff<WhepPlayResponse>>),
    Patch(Call<WebRtcPatchSessionRequest, WebRtcPatchSessionResponse>),
    SelectLayer(Call<WebRtcSelectLayerRequest, WebRtcSelectLayerResponse>),
    Delete(Call<WebRtcDeleteSessionRequest, WebRtcDeleteSessionResponse>),
}

pub struct Dispatcher(mpsc::Receiver<Command>);

impl Dispatcher {
    pub async fn recv(&mut self) -> Option<Command> {
        self.0.recv().await
    }
}

pub fn channel() -> (WebRtcSignaling, Dispatcher) {
    let open = Lane::new(64, 16 * 1024 * 1024);
    let control = Lane::new(128, 4 * 1024 * 1024);
    let close = Lane::new(64, 64 * 1024);
    let (tx, rx) = mpsc::channel(
        open.slots.available_permits()
            + control.slots.available_permits()
            + close.slots.available_permits(),
    );
    (
        WebRtcSignaling {
            tx,
            open,
            control,
            close,
            replies: Arc::new(Semaphore::new(16 * 1024 * 1024)),
        },
        Dispatcher(rx),
    )
}

#[cfg(feature = "test-support")]
pub fn test_reply<T>() -> (
    Responder<T>,
    oneshot::Receiver<Result<T, WebRtcSignalingError>>,
) {
    let (tx, rx) = oneshot::channel();
    (
        Responder {
            request_span: tracing::Span::none(),
            tx,
            decided: Arc::default(),
            deadline: Instant::now() + std::time::Duration::from_secs(10),
            _lease: Lane::new(1, 1).acquire(0).unwrap(),
            replies: Arc::new(Semaphore::new(1024)),
        },
        rx,
    )
}
