//! Shared accept loop for protocol drivers that own one task per TCP connection.

use std::{io, net::SocketAddr, time::Duration};

use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::{JoinError, JoinSet},
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

/// Commits an append-only engine output queue to a buffered transport.
/// The driver owns both the queue and this cursor for the connection lifetime.
pub struct OutboundWriter<W> {
    writer: W,
    accepted: usize,
}

impl<W: AsyncWrite + Unpin> OutboundWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            accepted: 0,
        }
    }

    /// Until this returns, the engine may append to the queue but must retain
    /// the original prefix. Cancelling a pending flush never resends that prefix.
    pub async fn commit_prefix(&mut self, queue: &[u8]) -> io::Result<usize> {
        if self.accepted == 0 {
            let n = self.writer.write(queue).await?;
            if n == 0 && !queue.is_empty() {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.accepted = n;
        }
        if self.accepted > queue.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "outbound prefix exceeds queue",
            ));
        }
        self.writer.flush().await?;
        Ok(std::mem::take(&mut self.accepted))
    }

    pub async fn flush(&mut self) -> io::Result<()> {
        self.writer.flush().await
    }
}

/// Holds the retry deadline across select cancellations. A descriptor shortage
/// pauses only this listener, leaving the driver's other I/O and timers live.
pub struct TcpAcceptor {
    listener: TcpListener,
    retry_at: Option<Instant>,
}

impl TcpAcceptor {
    pub fn new(listener: TcpListener) -> Self {
        Self {
            listener,
            retry_at: None,
        }
    }

    pub async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        loop {
            if let Some(at) = self.retry_at {
                time::sleep_until(at).await;
                self.retry_at = None;
            }
            match self.listener.accept().await {
                Ok((socket, addr)) => {
                    if let Err(error) = socket.set_nodelay(true) {
                        tracing::warn!(operation = "tcp.nodelay", kind = ?error.kind(), "failed to disable Nagle on accepted TCP stream");
                        continue;
                    }
                    return Ok((socket, addr));
                }
                Err(err) => self.retry(err)?,
            }
        }
    }

    fn retry(&mut self, err: io::Error) -> io::Result<()> {
        if matches!(err.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) {
            tracing::warn!(
                operation = "tcp.accept",
                os_code = err.raw_os_error(),
                "TCP accept paused for descriptor exhaustion"
            );
            self.retry_at = Some(Instant::now() + Duration::from_millis(200));
        } else if !matches!(
            err.kind(),
            io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::Interrupted
        ) {
            return Err(err);
        }
        Ok(())
    }
}

pub async fn serve_tcp<F>(
    listener: TcpListener,
    shutdown: CancellationToken,
    mut session: impl FnMut(TcpStream, SocketAddr, CancellationToken) -> F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let shutdown = shutdown.child_token();
    let _stop = shutdown.clone().drop_guard();
    let mut tasks = JoinSet::new();
    let mut listener = TcpAcceptor::new(listener);
    let result = loop {
        tokio::select! {
            _ = shutdown.cancelled() => break Ok(()),
            Some(result) = tasks.join_next() => observe_session_exit(result),
            accept = listener.accept(), if tasks.len()<1024 => match accept {
                Ok((socket, addr)) => { tasks.spawn(session(socket, addr, shutdown.child_token())); }
                Err(err) => break Err(err),
            }
        }
    };

    drop(listener);
    // Give active sessions a chance to clean up even when the listener failed.
    shutdown.cancel();
    if tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(result) = tasks.join_next().await {
            observe_session_exit(result);
        }
    })
    .await
    .is_err()
    {
        tracing::warn!(
            remaining = tasks.len(),
            "TCP sessions exceeded drain deadline"
        );
        tasks.shutdown().await;
    }
    result
}

fn observe_session_exit(result: Result<(), JoinError>) {
    if let Err(err) = result {
        yams_diagnostics::log_task_exit!("tcp.session", &err);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_flush_commits_the_original_prefix_exactly_once() {
        use tokio::io::{AsyncReadExt, BufWriter, duplex};
        let (tx, mut rx) = duplex(2);
        let mut writer = OutboundWriter::new(BufWriter::with_capacity(16, tx));
        tokio::select! {
            biased;
            res = writer.commit_prefix(b"abcd") => panic!("premature commit: {res:?}"),
            () = std::future::ready(()) => {}
        }
        let mut received = [0; 6];
        rx.read_exact(&mut received[..2]).await.unwrap();
        assert_eq!(writer.commit_prefix(b"abcdef").await.unwrap(), 4);
        rx.read_exact(&mut received[2..4]).await.unwrap();
        assert_eq!(writer.commit_prefix(b"ef").await.unwrap(), 2);
        rx.read_exact(&mut received[4..]).await.unwrap();
        assert_eq!(received, *b"abcdef");
    }

    #[tokio::test]
    async fn only_unexpected_session_exits_log_an_error_and_hide_panic_payloads() {
        let crashed = tokio::spawn(async { panic!("PRIVATE_PANIC_CONTENT") }).await;
        let cancelled = tokio::spawn(std::future::pending::<()>());
        cancelled.abort();
        let cancelled = cancelled.await;

        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(logs.writer())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            observe_session_exit(Ok(()));
            observe_session_exit(cancelled);
            observe_session_exit(crashed);
        });
        let output = logs.contents();
        assert_eq!(output.lines().count(), 1);
        for token in ["ERROR", "tcp.session", "task_id=", "task.panicked"] {
            assert!(output.contains(token), "{output}");
        }
        assert!(!output.contains("PRIVATE_"));
    }

    #[tokio::test(start_paused = true)]
    async fn descriptor_backoff_survives_cancelled_accepts_without_blocking_other_work() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut acceptor = TcpAcceptor::new(listener);
        for code in [libc::EMFILE, libc::ENFILE] {
            let _peer = TcpStream::connect(addr).await.unwrap();
            acceptor.retry(io::Error::from_raw_os_error(code)).unwrap();
            let start = Instant::now();
            for _ in 0..2 {
                assert!(
                    time::timeout(Duration::from_millis(50), acceptor.accept())
                        .await
                        .is_err()
                );
            }
            acceptor.accept().await.unwrap();
            assert_eq!(start.elapsed(), Duration::from_millis(200));
        }
        assert!(
            acceptor
                .retry(io::ErrorKind::PermissionDenied.into())
                .is_err()
        );
    }

    #[tokio::test]
    async fn accept_disables_nagle_before_starting_the_session() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let stop = shutdown.clone();
        let server = tokio::spawn(serve_tcp(listener, shutdown, move |socket, _, _| {
            assert!(socket.nodelay().unwrap());
            stop.cancel();
            async {}
        }));
        let _client = TcpStream::connect(addr).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
