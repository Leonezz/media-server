//! Per-request media bytes belong to the Body. Only the connection knows
//! how many bytes (including HTTP framing) the transport accepted.
use std::{
    io::{self, IoSlice},
    pin::Pin,
    task::{Context, Poll},
    time::Instant,
};

use axum::{body::Body, response::Response};
use http_body::{Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

use super::delivery::{Outcome, PendingRequest};
use crate::sessions::PlaybackLifetime;

pub(super) fn observe_response(
    mut response: Response,
    request: PendingRequest,
    started: Instant,
    shutdown: Option<CancellationToken>,
) -> Response {
    let Some(scopes) = request.on_status(response.status()) else {
        return response;
    };
    let mut lifetime = response
        .extensions_mut()
        .remove::<PlaybackLifetime>()
        .unwrap_or_default();
    lifetime.shutdown = lifetime.shutdown.or(shutdown);
    for stats in scopes.iter() {
        stats.begin();
    }
    let protocol = scopes.protocol.name();
    let bytes = observability::counter!("yams_http_body_bytes_total", "protocol" => protocol);
    let active = observability::gauge!("yams_http_bodies_active", "protocol" => protocol);
    active.increment(1.0);
    response.map(|body| {
        Body::new(ObservedBody {
            body,
            lifetime,
            first: Some(started),
            report: Some(move |fact| match fact {
                Fact::Chunk(size, first) => {
                    for stats in scopes.iter() {
                        stats.chunk(size, first);
                    }
                    bytes.increment(size);
                    if let Some(d) = first {
                        observability::histogram!("yams_http_body_first_byte_ms", "protocol" => protocol)
                            .record(d.as_secs_f64() * 1000.0);
                    }
                }
                Fact::End(outcome) => {
                    for stats in scopes.iter() {
                        stats.finish(outcome);
                    }
                    active.decrement(1.0);
                    observability::counter!("yams_http_bodies_total", "protocol" => protocol,
                        "outcome" => outcome.label()).increment(1);
                }
            }),
        })
    })
}

enum Fact {
    Chunk(u64, Option<std::time::Duration>),
    End(Outcome),
}

struct ObservedBody<F: FnMut(Fact)> {
    body: Body,
    lifetime: PlaybackLifetime,
    first: Option<Instant>,
    report: Option<F>,
}

impl<F: FnMut(Fact)> ObservedBody<F> {
    fn finish(&mut self, outcome: Outcome) {
        if let Some(mut report) = self.report.take() {
            report(Fact::End(outcome));
        }
    }

    fn end_or(&self, fallback: Outcome) -> Outcome {
        match self.lifetime.interrupted() {
            Some("shutdown") => Outcome::Shutdown,
            Some("grant_expired") => Outcome::GrantExpired,
            _ => fallback,
        }
    }
}

impl<F: FnMut(Fact)> Drop for ObservedBody<F> {
    fn drop(&mut self) {
        self.finish(self.end_or(Outcome::Dropped));
    }
}

fn body_failure(error: &axum::Error) -> Outcome {
    for err in yams_diagnostics::causes(error) {
        if err.is::<super::InterruptedTransfer>() {
            return Outcome::Shutdown;
        }
        if let Some(io) = err.downcast_ref::<io::Error>() {
            return match io.kind() {
                io::ErrorKind::PermissionDenied => Outcome::GrantExpired,
                io::ErrorKind::TimedOut => Outcome::TimedOut,
                _ => Outcome::Failed,
            };
        }
    }
    Outcome::Failed
}

// Count actual polled bytes. Hyper may drop a fixed-size response immediately
// after the last frame without polling None. Keep both transport hints intact.
impl<F: FnMut(Fact) + Unpin> http_body::Body for ObservedBody<F> {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.body).poll_frame(cx);
        match &result {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref()
                    && !data.is_empty()
                    && let Some(report) = &mut this.report
                {
                    report(Fact::Chunk(
                        data.len() as u64,
                        this.first.take().map(|start| start.elapsed()),
                    ));
                }
                if this.body.is_end_stream() {
                    this.finish(Outcome::Completed);
                }
            }
            Poll::Ready(Some(Err(err))) => this.finish(body_failure(err)),
            Poll::Ready(None) => this.finish(this.end_or(Outcome::Completed)),
            Poll::Pending => {}
        }
        result
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

pub(super) fn observe_socket<S: AsyncRead + AsyncWrite + Unpin>(
    socket: S,
    active: bool,
) -> impl AsyncRead + AsyncWrite + Unpin {
    let bytes = active
        .then(|| observability::counter!("yams_transport_bytes_written_total","protocol"=>"http"));
    ObservedIo {
        socket,
        report: move |n| {
            // The H1 driver owns a single response. Multiplexed H2
            // connections have no watchdog in the socket task.
            if let Some(progress) = super::watch_delivery::current() {
                progress.accepted();
            }
            if let Some(counter) = &bytes {
                counter.increment(n)
            }
        },
    }
}

struct ObservedIo<S, F> {
    socket: S,
    report: F,
}

impl<S: AsyncRead + Unpin, F: Unpin> AsyncRead for ObservedIo<S, F> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin, F: Fn(u64) + Unpin> AsyncWrite for ObservedIo<S, F> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = result
            && n != 0
        {
            (self.report)(n as u64);
        }
        result
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = result
            && n != 0
        {
            (self.report)(n as u64);
        }
        result
    }
    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::delivery::{DeliveryStats, Protocol, WindowDelivery};
    use http_body::Body as _;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn response_construction_and_drop_do_not_report_delivery() {
        let stats = Arc::new(DeliveryStats::default());
        let make = || {
            observe_response(
                Response::new(Body::from("hello")),
                PendingRequest::new(Protocol::Hls, Some(stats.clone()), None),
                Instant::now(),
                None,
            )
            .into_body()
        };
        drop(make());
        let mut body = make();
        assert_eq!(body.size_hint().exact(), Some(5));
        let before = stats.snapshot(Instant::now());
        assert_eq!(
            (before.body_bytes, before.dropped, before.active_bodies),
            (0, 1, 1)
        );
        std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .unwrap()
            .unwrap();
        assert!(body.is_end_stream());
        drop(body);
        let after = stats.snapshot(Instant::now());
        assert_eq!(
            (
                after.body_bytes,
                after.completed,
                after.first_byte.count,
                after.active_bodies
            ),
            (5, 1, 1, 0)
        );
    }

    #[tokio::test]
    async fn a_200_can_still_fail_after_first_byte_and_only_its_window_is_charged() {
        use axum::body::{Bytes, to_bytes};
        let stats = Arc::new(DeliveryStats::default());
        let window = WindowDelivery::default();
        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::BrokenPipe,
        ] {
            let frames = futures::stream::iter([
                Ok(Bytes::new()),
                Ok(Bytes::from_static(b"ab")),
                Ok(Bytes::from_static(b"c")),
                Err(io::Error::from(kind)),
            ]);
            let response = Response::new(Body::from_stream(frames));
            let pending = PendingRequest::new(Protocol::Dash, Some(stats.clone()), Some("segment"));
            pending
                .window()
                .unwrap()
                .bind(&window, "win-1", Arc::default());
            let response = observe_response(response, pending, Instant::now(), None);
            assert!(to_bytes(response.into_body(), 1024).await.is_err());
        }
        let snapshots = window.snapshot(Instant::now());
        assert_eq!(snapshots.hls.requests, 0);
        for snap in [stats.snapshot(Instant::now()), snapshots.dash] {
            assert_eq!(
                (snap.requests, snap.request_errors, snap.active_bodies),
                (3, 0, 0)
            );
            assert_eq!(
                (
                    snap.completed,
                    snap.dropped,
                    snap.failed,
                    snap.grant_expired,
                    snap.timed_out
                ),
                (0, 0, 1, 1, 1)
            );
            assert_eq!((snap.first_byte.count, snap.body_bytes), (3, 9));
        }
    }

    #[tokio::test]
    async fn short_writes_pending_and_errors_count_only_accepted_bytes() {
        use futures::FutureExt;
        let bytes = AtomicU64::new(0);
        let (socket, mut peer) = tokio::io::duplex(3);
        let mut io = ObservedIo {
            socket,
            report: |n| {
                bytes.fetch_add(n, Ordering::Relaxed);
            },
        };
        let n = io.write(b"hello").await.unwrap();
        assert_eq!(n, 3);
        assert!(io.write(b"pending").now_or_never().is_none());
        assert_eq!(bytes.load(Ordering::Relaxed), 3);
        peer.read_exact(&mut [0u8; 3]).await.unwrap();
        let written = io
            .write_vectored(&[IoSlice::new(b"ab"), IoSlice::new(b"cd")])
            .await
            .unwrap();
        drop(peer);
        assert!(io.write(b"lost").await.is_err());
        assert_eq!(bytes.load(Ordering::Relaxed), 3 + written as u64);
    }
}
