//! Process signals belong to the host. Services own their shutdown sequence.
use std::io;

/// Wait for Ctrl+C or a Unix service manager's termination request.
pub async fn signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix;

        let mut terminate = unix::signal(unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
