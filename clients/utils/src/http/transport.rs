use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::timeout,
};

use crate::{
    errors::{ClientUtilsError, ClientUtilsResult},
    tap::{TapEvent, TapHandshakeEvent, WireTap},
    tls::{ClientTlsConfig, RustlsClientStream},
};

use super::HttpEndpoint;

/// TCP or TLS stream shared by both HTTP backends.
pub(super) enum MaybeTlsStream {
    Plain(TcpStream),
    Tls(Box<RustlsClientStream<TcpStream>>),
}

impl MaybeTlsStream {
    pub(super) async fn dial<T: WireTap>(
        endpoint: &HttpEndpoint,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: &Arc<Mutex<T>>,
    ) -> ClientUtilsResult<Self> {
        let t0 = Instant::now();
        let tcp = timeout(
            connect_timeout,
            TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
        )
        .await
        .map_err(|_| ClientUtilsError::Timeout)??;
        let _ = tcp.set_nodelay(true);
        let local_addr = tcp.local_addr()?;
        let peer_addr = tcp.peer_addr()?;
        let connect_dur = t0.elapsed();

        if T::ENABLED
            && let Ok(mut guard) = tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Handshake(TapHandshakeEvent::TcpConnected {
                    local_addr,
                    peer_addr,
                    duration: connect_dur,
                }),
            );
        }

        if endpoint.is_tls {
            let rustls_cfg = tls_cfg.build_rustls_config();
            let mut shared_tap = tap.clone();
            let tls_stream = timeout(
                connect_timeout,
                RustlsClientStream::connect_with_tap(
                    tcp,
                    &endpoint.host,
                    rustls_cfg,
                    &mut shared_tap,
                ),
            )
            .await
            .map_err(|_| ClientUtilsError::Timeout)??;
            Ok(Self::Tls(Box::new(tls_stream)))
        } else {
            Ok(Self::Plain(tcp))
        }
    }
}

impl AsyncRead for MaybeTlsStream {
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

impl AsyncWrite for MaybeTlsStream {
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
