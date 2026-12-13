//! Shared accept loop for protocol drivers that own one task per TCP connection.

use std::{io, net::SocketAddr, time::Duration};

use tokio::{
    net::{TcpListener, TcpStream},
    task::{JoinError, JoinSet},
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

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
                        tracing::warn!(%error, "failed to disable Nagle on accepted TCP stream");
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
            tracing::warn!(%err, "TCP accept paused for descriptor exhaustion");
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
        tracing::warn!(%err, "TCP session task failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
