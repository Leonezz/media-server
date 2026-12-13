//! Shared accept loop for protocol drivers that own one task per TCP connection.

use std::{io, net::SocketAddr};

use tokio::{
    net::{TcpListener, TcpStream},
    task::{JoinError, JoinSet},
};
use tokio_util::sync::CancellationToken;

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
    let result = loop {
        tokio::select! {
            _ = shutdown.cancelled() => break Ok(()),
            Some(result) = tasks.join_next() => observe_session_exit(result),
            accept = listener.accept(), if tasks.len()<1024 => match accept {
                Ok((socket, addr)) => {
                    if let Err(error) = socket.set_nodelay(true) {
                        tracing::warn!(%error, "failed to disable Nagle on accepted TCP stream");
                        continue;
                    }
                    tasks.spawn(session(socket, addr, shutdown.child_token()));
                }
                Err(err) if matches!(err.kind(),
                    io::ErrorKind::ConnectionAborted |
                    io::ErrorKind::ConnectionReset |
                    io::ErrorKind::Interrupted
                ) => continue,
                Err(err) if matches!(err.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                    tracing::warn!(%err, "TCP accept paused for descriptor exhaustion");
                    tokio::select! {
                        _ = shutdown.cancelled() => break Ok(()),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
                    }
                }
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
