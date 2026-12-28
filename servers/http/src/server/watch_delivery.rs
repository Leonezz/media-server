//! Hyper does not poll a response Body while waiting for flow control. Arm
//! the deadline in the task which owns the transfer, not a producer task.
//! HTTP/1 has one active response, HTTP/2 and HTTP/3 one task per stream.
use std::{
    cell::RefCell,
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    response::Response,
};
use futures::TryStreamExt;
use tokio::time::{Instant, Sleep, sleep_until};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

// Idle watches emit a keep-alive every two seconds. Enqueuing a keep-alive
// must not renew the deadline when the transport stops accepting bytes.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Set only after node-wide authorization and a successful watch bootstrap.
#[derive(Clone, Copy)]
pub(crate) struct WatchGrant(pub Option<Instant>);

tokio::task_local! {
    // Hyper supplies an opaque future to its executor. Only its own service
    // invocation can identify an authorized watch inside that future.
    static TIMER: RefCell<Option<Timer>>;
}

struct Timer {
    grant: Option<Instant>,
    progress: Progress,
    alarm: Pin<Box<Sleep>>,
    shutdown: Pin<Box<WaitForCancellationFutureOwned>>,
}

/// Neither the driver nor a queued chunk may keep a finished watch alive.
#[derive(Clone)]
pub(crate) struct Progress(Weak<Mutex<Instant>>);

impl Progress {
    pub(crate) fn accepted(&self) {
        if let Some(last) = self.0.upgrade() {
            *last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        }
    }
}

pub(crate) fn current() -> Option<Progress> {
    TIMER
        .try_with(|slot| slot.borrow().as_ref().map(|t| t.progress.clone()))
        .unwrap_or(None)
}

// Hyper multiplexes H2 writes. A connection-wide write (including another
// stream's PING) says nothing about this stream. Retain the bytes until
// Hyper / h2 has consumed the last slice of this DATA frame.
struct H2Frame {
    bytes: Bytes,
    progress: Progress,
}

impl AsRef<[u8]> for H2Frame {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for H2Frame {
    fn drop(&mut self) {
        self.progress.accepted();
    }
}

pub(crate) fn protect(mut response: Response, h2: bool, stop: &CancellationToken) -> Response {
    let Some(WatchGrant(grant)) = response.extensions_mut().remove() else {
        return response;
    };
    let now = Instant::now();
    let last = Arc::new(Mutex::new(now));
    let stall = now + WRITE_TIMEOUT;
    TIMER.with(|slot| {
        slot.replace(Some(Timer {
            grant,
            progress: Progress(Arc::downgrade(&last)),
            alarm: Box::pin(sleep_until(grant.map_or(stall, |at| at.min(stall)))),
            shutdown: Box::pin(stop.clone().cancelled_owned()),
        }));
    });
    response.map(|body| {
        Body::from_stream(body.into_data_stream().map_ok(move |bytes| {
            if h2 && !bytes.is_empty() {
                Bytes::from_owner(H2Frame {
                    bytes,
                    progress: Progress(Arc::downgrade(&last)),
                })
            } else {
                bytes
            }
        }))
    })
}

fn expired(cx: &mut Context<'_>) -> bool {
    TIMER.with(|state| {
        let mut slot = state.borrow_mut();
        let Some(timer) = slot.as_mut() else {
            return false;
        };
        let Some(last) = timer.progress.0.upgrade() else {
            // HTTP/1 keep-alive may outlive the SSE response.
            *slot = None;
            return false;
        };
        // The host has already given healthy watches a bounded drain
        // window. A stream waiting for flow control must now yield its lease.
        if timer.shutdown.as_mut().poll(cx).is_ready() {
            return true;
        }
        if timer.alarm.as_mut().poll(cx).is_pending() {
            return false;
        }
        let now = Instant::now();
        if timer.grant.is_some_and(|at| now >= at) {
            tracing::debug!(
                operation = "http.node.watch",
                code = "node.grant_expired",
                "Ending node watch at grant expiry"
            );
            return true;
        }
        let stall = *last.lock().unwrap_or_else(|e| e.into_inner()) + WRITE_TIMEOUT;
        if now >= stall {
            tracing::warn!(
                operation = "http.node.watch",
                code = "node.write_stalled",
                timeout_s = WRITE_TIMEOUT.as_secs(),
                "Closing stalled node watch"
            );
            return true;
        }
        timer
            .alarm
            .as_mut()
            .reset(timer.grant.map_or(stall, |at| at.min(stall)));
        timer.alarm.as_mut().poll(cx).is_ready()
    })
}

/// Dropping the transfer releases the receiver and its lease even when
/// the peer never sends another window update. Check again after polling
/// to register a timer installed by the service in this very poll.
pub(crate) async fn drive<F: Future>(transfer: F) -> Option<F::Output> {
    tokio::pin!(transfer);
    TIMER
        .scope(
            RefCell::new(None),
            poll_fn(|cx| {
                if expired(cx) {
                    return Poll::Ready(None);
                }
                match transfer.as_mut().poll(cx) {
                    Poll::Pending if expired(cx) => Poll::Ready(None),
                    other => other.map(Some),
                }
            }),
        )
        .await
}
