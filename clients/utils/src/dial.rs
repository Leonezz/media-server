use std::{
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, lookup_host},
    time::timeout_at,
};

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult},
    tap::{TapEvent, TapHandshakeEvent, WireTap},
    tls::{ClientTlsConfig, RustlsClientStream},
};

/// Every stage runs under the original deadline. Dropping the future closes
/// the in-progress socket and drops the TLS state without a detached task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialStage {
    Resolve,
    Connect,
    Configure,
    Tls,
    Protocol,
}

pub struct ConnectedStream {
    pub stream: TransportStream,
    pub local_addr: SocketAddr,
    pub peer_addr: SocketAddr,
}
pub enum TransportStream {
    Plain(TcpStream),
    Tls(Box<RustlsClientStream<TcpStream>>),
}

pub struct Dialer<'a> {
    timeout: Duration,
    tls: Option<&'a ClientTlsConfig>,
}
impl<'a> Dialer<'a> {
    pub fn new(timeout: Duration, tls: Option<&'a ClientTlsConfig>) -> Self {
        Self { timeout, tls }
    }
    pub async fn connect<T: WireTap>(
        &self,
        host: &str,
        port: u16,
        tap: &mut T,
    ) -> ClientUtilsResult<ConnectedStream> {
        let start = Instant::now();
        let deadline = tokio::time::Instant::now()
            .checked_add(self.timeout)
            .ok_or(ClientUtilsError::DialTimeout(DialStage::Resolve))?;
        let addresses: Vec<_> = stage(deadline, DialStage::Resolve, lookup_host((host, port)))
            .await?
            .collect();
        let tcp = stage(
            deadline,
            DialStage::Connect,
            TcpStream::connect(addresses.as_slice()),
        )
        .await?;
        let (local_addr, peer_addr) = stage(deadline, DialStage::Configure, async {
            tcp.set_nodelay(true)?;
            Ok::<_, std::io::Error>((tcp.local_addr()?, tcp.peer_addr()?))
        })
        .await?;
        if T::ENABLED {
            tap.on_event(
                Instant::now(),
                TapEvent::Handshake(TapHandshakeEvent::TcpConnected {
                    local_addr,
                    peer_addr,
                    duration: start.elapsed(),
                }),
            );
        }
        let stream = if let Some(tls) = self.tls {
            let tls = stage(
                deadline,
                DialStage::Tls,
                RustlsClientStream::connect_with_tap(tcp, host, tls.build_rustls_config(), tap),
            )
            .await?;
            TransportStream::Tls(Box::new(tls))
        } else {
            TransportStream::Plain(tcp)
        };
        Ok(ConnectedStream {
            stream,
            local_addr,
            peer_addr,
        })
    }
}
async fn stage<T, E: Into<ClientUtilsError>>(
    deadline: tokio::time::Instant,
    stage: DialStage,
    operation: impl Future<Output = Result<T, E>>,
) -> ClientUtilsResult<T> {
    if deadline <= tokio::time::Instant::now() {
        return Err(ClientUtilsError::DialTimeout(stage));
    }
    timeout_at(deadline, operation)
        .await
        .map_err(|_| ClientUtilsError::DialTimeout(stage))?
        .map_err(|source| ClientUtilsError::Dial {
            stage,
            source: Box::new(source.into()),
        })
}

impl AsyncRead for TransportStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Deadline for an outstanding transport operation outside the engine
/// (e.g. a TLS flush or UDP send). Polling it again never renews the budget.
#[derive(Default)]
pub struct PendingWrite(Option<tokio::time::Instant>);
impl PendingWrite {
    pub fn start(&mut self) {
        self.0.get_or_insert_with(tokio::time::Instant::now);
    }
    pub fn complete(&mut self) {
        self.0 = None;
    }
    pub fn is_pending(&self) -> bool {
        self.0.is_some()
    }
    pub async fn stalled(&self, limit: Duration) {
        match self.0.and_then(|since| since.checked_add(limit)) {
            Some(deadline) if !limit.is_zero() => tokio::time::sleep_until(deadline).await,
            _ => std::future::pending().await,
        };
    }
}

/// One cancellation-safe TCP/TLS write or flush. The owner advances its
/// protocol cursor only after a positive acknowledgment.
pub async fn write_step(
    stream: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
) -> std::io::Result<Option<usize>> {
    use tokio::io::AsyncWriteExt;
    if bytes.is_empty() {
        stream.flush().await?;
        return Ok(None);
    }
    let n = stream.write(&bytes[..bytes.len().min(64 * 1024)]).await?;
    if n == 0 {
        return Err(std::io::ErrorKind::WriteZero.into());
    }
    Ok(Some(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tap::{MemoryTap, NoopTap};
    use tokio::net::TcpListener;
    #[tokio::test]
    async fn deadline_includes_the_handshake_and_tap_follows_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let tls = ClientTlsConfig::default();
        let mut tap = MemoryTap::new();
        let client = Dialer::new(Duration::from_millis(100), Some(&tls));
        let (result, socket) = tokio::join!(
            client.connect("127.0.0.1", peer.port(), &mut tap),
            listener.accept()
        );
        let (_, local) = socket.unwrap();
        assert!(matches!(
            result,
            Err(ClientUtilsError::DialTimeout(DialStage::Tls))
        ));
        assert!(
            matches!(&tap.snapshot()[..],[(_,TapEvent::Handshake(TapHandshakeEvent::TcpConnected{peer_addr,local_addr,..}))] if *peer_addr==peer && *local_addr==local)
        );
    }
    #[tokio::test]
    async fn expiry_before_resolution_does_not_open_a_socket() {
        let err = Dialer::new(Duration::ZERO, None)
            .connect("127.0.0.1", 1, &mut NoopTap)
            .await;
        assert!(matches!(
            err,
            Err(ClientUtilsError::DialTimeout(DialStage::Resolve))
        ));
    }
}
