//! Per-request media bytes belong to the Body. Only the connection knows
//! how many bytes (including HTTP framing) the transport accepted.
use std::{
    io::{self, IoSlice},
    pin::Pin,
    task::{Context, Poll},
};

use axum::body::Body;
use http_body::{Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub(super) fn observe_body(body: Body, protocol: &'static str) -> Body {
    let bytes = observability::counter!("yams_http_body_bytes_total","protocol"=>protocol);
    count_body(body, move |n| bytes.increment(n))
}

fn count_body(body: Body, report: impl Fn(u64) + Unpin + Send + 'static) -> Body {
    Body::new(ObservedBody { body, report })
}

struct ObservedBody<F> {
    body: Body,
    report: F,
}

// Preserve length and end-of-stream hints. Enabling observation must not
// turn a fixed-length response into a chunked one.
impl<F: Fn(u64) + Unpin> http_body::Body for ObservedBody<F> {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &result
            && let Some(data) = frame.data_ref()
            && !data.is_empty()
        {
            (self.report)(data.len() as u64);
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
    use http_body::Body as _;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn response_construction_and_drop_do_not_report_delivery() {
        let bytes = Arc::new(AtomicU64::new(0));
        let make = || {
            let bytes = bytes.clone();
            count_body(Body::from("hello"), move |n| {
                bytes.fetch_add(n, Ordering::Relaxed);
            })
        };
        drop(make());
        let mut body = make();
        assert_eq!(body.size_hint().exact(), Some(5));
        assert_eq!(bytes.load(Ordering::Relaxed), 0);
        std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .unwrap()
            .unwrap();
        assert!(body.is_end_stream());
        assert_eq!(bytes.load(Ordering::Relaxed), 5);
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
