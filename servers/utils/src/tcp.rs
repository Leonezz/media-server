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
    let mut tasks = JoinSet::new();
    let result = loop {
        tokio::select! {
            _ = shutdown.cancelled() => break Ok(()),
            Some(result) = tasks.join_next() => observe_session_exit(result),
            accept = listener.accept() => match accept {
                Ok((socket, addr)) => {
                    tasks.spawn(session(socket, addr, shutdown.clone()));
                }
                Err(err) if matches!(err.kind(),
                    io::ErrorKind::ConnectionAborted |
                    io::ErrorKind::ConnectionReset |
                    io::ErrorKind::Interrupted
                ) => continue,
                Err(err) => break Err(err),
            }
        }
    };

    drop(listener);
    // Give active sessions a chance to clean up even when the listener failed.
    shutdown.cancel();
    while let Some(result) = tasks.join_next().await {
        observe_session_exit(result);
    }
    result
}

fn observe_session_exit(result: Result<(), JoinError>) {
    if let Err(err) = result {
        tracing::warn!(%err, "TCP session task failed");
    }
}
