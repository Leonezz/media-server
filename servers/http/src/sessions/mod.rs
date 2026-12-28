pub mod cmaf;
pub mod cmaf_packager;
pub mod httpflv;
pub mod httpfmp4;
pub(crate) mod lookahead;
pub mod vod;

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use tokio::time::{Instant, Sleep};
use tokio_util::sync::CancellationToken;

use observability::{Introspectable, NodeGuard, ObservabilityHub};
use stream_types::StreamIdentifier;

pub(crate) const STREAM_CENTER_CONTROL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(5);

pub(crate) enum BoundedControl<T> {
    Ready(T),
    GrantExpired,
    Timeout(tokio::time::error::Elapsed),
}

/// One monotonic timer follows a grant from centre admission through
/// lookahead and delivery. The session only retains the deadline.
pub(crate) struct GrantDeadline(Option<Pin<Box<Sleep>>>);

impl GrantDeadline {
    pub(crate) fn new(expires_at: Option<Instant>) -> Self {
        Self(expires_at.map(|at| Box::pin(tokio::time::sleep_until(at))))
    }

    fn is_expired(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|timer| timer.deadline() <= Instant::now())
    }

    /// Do not start work after expiry or return a value that arrived too late.
    pub(crate) async fn run<F: Future>(&mut self, work: F) -> Option<F::Output> {
        if self.0.is_none() {
            return Some(work.await);
        }
        tokio::select! {
            biased;
            _ = &mut *self => None,
            result = work => (!self.is_expired()).then_some(result),
        }
    }

    pub(crate) async fn run_control<F: Future>(&mut self, work: F) -> BoundedControl<F::Output> {
        match self
            .run(tokio::time::timeout(STREAM_CENTER_CONTROL_TIMEOUT, work))
            .await
        {
            None => BoundedControl::GrantExpired,
            Some(Ok(value)) => BoundedControl::Ready(value),
            Some(Err(elapsed)) => BoundedControl::Timeout(elapsed),
        }
    }
}

impl Future for GrantDeadline {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.0 {
            Some(timer) if timer.deadline() <= Instant::now() => Poll::Ready(()),
            Some(timer) => timer.as_mut().poll(cx),
            None => Poll::Pending,
        }
    }
}

/// A request can be cancelled while preparing a subscription or ingest,
/// before there is a response body to record the reason.
#[derive(Debug)]
struct SessionGuard<N: Introspectable> {
    node: Option<NodeGuard<N>>,
    shutdown: Option<CancellationToken>,
}

impl<N: Introspectable> Default for SessionGuard<N> {
    fn default() -> Self {
        Self {
            node: None,
            shutdown: None,
        }
    }
}

impl<N: Introspectable> SessionGuard<N> {
    fn register(
        hub: &ObservabilityHub,
        session_id: &str,
        shutdown: Option<&CancellationToken>,
        stream: &StreamIdentifier,
        role: &'static str,
        make_node: impl FnOnce(String) -> N,
    ) -> Self {
        if !hub.is_active() {
            return Self::default();
        }
        let stream = stream.to_string();
        let labels = BTreeMap::from([
            ("stream".to_owned(), stream.clone()),
            ("role".to_owned(), role.to_owned()),
        ]);
        Self {
            node: Some(hub.register(session_id, labels, make_node(stream))),
            shutdown: shutdown.cloned(),
        }
    }

    fn close(&mut self, reason: &str) {
        if let Some(node) = self.node.take() {
            node.close_with(reason);
        }
    }
}

impl<N: Introspectable> Drop for SessionGuard<N> {
    fn drop(&mut self) {
        if self.node.is_none() {
            return;
        }
        let reason = if self
            .shutdown
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            "shutdown"
        } else {
            "client_disconnected"
        };
        self.close(reason);
    }
}

/// Shutdown can stop polling outside the inner stream. Both the subscription
/// and the response observer must still attribute that drop to the server.
#[derive(Clone, Default)]
pub(crate) struct PlaybackLifetime {
    pub expires_at: Option<Instant>,
    pub shutdown: Option<CancellationToken>,
}

impl PlaybackLifetime {
    pub(crate) fn interrupted(&self) -> Option<&'static str> {
        if self.shutdown.as_ref().is_some_and(|s| s.is_cancelled()) {
            Some("shutdown")
        } else if self.expires_at.is_some_and(|t| t <= Instant::now()) {
            Some("grant_expired")
        } else {
            None
        }
    }
}
