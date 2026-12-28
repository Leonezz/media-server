use std::{
    future::poll_fn,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, lookup_host},
    time::sleep_until,
};

use crate::{
    errors::{NetworkError, NetworkResult},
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
    /// Original dial deadline, including DNS, TCP and TLS time already spent.
    pub setup_deadline: Instant,
}
pub enum TransportStream {
    Plain(TcpStream),
    Tls(Box<RustlsClientStream<TcpStream>>),
}

impl TransportStream {
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        match self {
            Self::Plain(_) => None,
            Self::Tls(tls) => tls.alpn_protocol(),
        }
    }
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
    ) -> NetworkResult<ConnectedStream> {
        let tls_cfg = self
            .tls
            .map(ClientTlsConfig::build_rustls_config)
            .transpose()?;
        let start = Instant::now();
        let deadline = tokio::time::Instant::now()
            .checked_add(self.timeout)
            .ok_or(NetworkError::InvalidTimeout)?;
        let addresses: Vec<_> = stage(deadline, DialStage::Resolve, lookup_host((host, port)))
            .await?
            .collect();
        let tcp = stage(
            deadline,
            DialStage::Connect,
            connect_candidates(&addresses, TcpStream::connect),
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
        let stream = if let Some(rustls_cfg) = tls_cfg {
            let tls = stage(
                deadline,
                DialStage::Tls,
                RustlsClientStream::connect_with_tap(tcp, host, rustls_cfg, tap),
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
            setup_deadline: deadline.into_std(),
        })
    }
}

// RFC 8305 §§4–5. Retain the resolver's first choice and each family's
// relative order. Only TCP establishment is raced. TLS, taps, credentials
// and protocol messages belong exclusively to the winning socket.
const CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(250);
const MINIMUM_ATTEMPT_DELAY: Duration = Duration::from_millis(100);
const MAX_PENDING_CONNECTS: usize = 4;

fn interleaved(addresses: &[SocketAddr]) -> impl Iterator<Item = SocketAddr> + '_ {
    let family = |ipv6| {
        let mut seen = std::collections::HashSet::new();
        addresses
            .iter()
            .copied()
            .filter(move |addr| addr.is_ipv6() == ipv6 && seen.insert(*addr))
    };
    let mut v4 = family(false);
    let mut v6 = family(true);
    let mut prefer_v6 = addresses.first().is_some_and(SocketAddr::is_ipv6);
    std::iter::from_fn(move || {
        let next = if prefer_v6 {
            v6.next().or_else(|| v4.next())
        } else {
            v4.next().or_else(|| v6.next())
        };
        prefer_v6 = !prefer_v6;
        next
    })
}

async fn connect_candidates<T, F: Future<Output = std::io::Result<T>>>(
    addresses: &[SocketAddr],
    mut dial: impl FnMut(SocketAddr) -> F,
) -> std::io::Result<T> {
    if let [addr] = addresses {
        return dial(*addr).await;
    }
    let mut candidates = interleaved(addresses).peekable();
    let Some(first) = candidates.next() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "no addresses resolved",
        ));
    };
    let mut pending = Vec::with_capacity(MAX_PENDING_CONNECTS);
    let mut started = tokio::time::Instant::now();
    pending.push((first, Box::pin(dial(first))));
    let mut delay = CONNECTION_ATTEMPT_DELAY;
    loop {
        let next = started + delay;
        let can_start = candidates.peek().is_some();
        tokio::select! {
            biased;
            // Poll at most four sockets in launch order. A ready socket wins
            // over the next launch tick, even after a delayed wake-up.
            (index, result) = poll_fn(|cx| {
                for (index, (_, socket)) in pending.iter_mut().enumerate() {
                    if let Poll::Ready(result) = socket.as_mut().poll(cx) {
                        return Poll::Ready((index, result));
                    }
                }
                Poll::Pending
            }), if !pending.is_empty() => {
                drop(pending.remove(index));
                match result {
                    Ok(socket) => return Ok(socket),
                    Err(error) if pending.is_empty() && !can_start => return Err(error),
                    Err(_) => delay = MINIMUM_ATTEMPT_DELAY,
                }
            },
            () = sleep_until(next), if can_start => {
                if let Some(addr) = candidates.next() {
                    if pending.len() == MAX_PENDING_CONNECTS {
                        // Local resource policy. Keep the oldest live attempt
                        // of each family, rotating the oldest additional one
                        // only when a new address is due. An unresponsive
                        // prefix must not monopolize the entire dial deadline.
                        let victim = pending.iter().enumerate().position(|(i, (peer, _))| {
                            pending[..i].iter().any(|(earlier, _)| earlier.is_ipv6() == peer.is_ipv6())
                        }).expect("four pending attempts must include a repeated address family");
                        drop(pending.remove(victim));
                    }
                    started = tokio::time::Instant::now();
                    pending.push((addr, Box::pin(dial(addr))));
                    delay = CONNECTION_ATTEMPT_DELAY;
                }
            }
        }
    }
}

async fn stage<T, E: Into<NetworkError>>(
    deadline: tokio::time::Instant,
    stage: DialStage,
    operation: impl Future<Output = Result<T, E>>,
) -> NetworkResult<T> {
    if deadline <= tokio::time::Instant::now() {
        return Err(NetworkError::DialTimeout(stage));
    }
    // On a late wake-up an expired deadline takes precedence over launching
    // another candidate, including when both timers expired in the same tick.
    tokio::select! {
        biased;
        () = sleep_until(deadline) => Err(NetworkError::DialTimeout(stage)),
        result = operation => result.map_err(|source| NetworkError::Dial {
            stage,
            source: Box::new(source.into()),
        }),
    }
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

/// Wait for a driver action, remaining pending when there is no scheduled work.
pub async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d.into()).await,
        None => std::future::pending().await,
    }
}

/// Arm only the earliest timer. The setup budget includes the entire handshake
/// and wins ties even when the driver wakes after both timers have expired.
pub async fn wait_protocol_timer(
    engine: Option<Instant>,
    setup: Option<Instant>,
) -> NetworkResult<()> {
    if let Some(limit) = setup
        && engine.is_none_or(|next| limit <= next)
    {
        tokio::time::sleep_until(limit.into()).await;
        return Err(NetworkError::DialTimeout(DialStage::Protocol));
    }
    wait_deadline(engine).await;
    Ok(())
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

    #[test]
    fn first_choice_and_per_family_order_survive_interleaving_and_duplicates() {
        let v4 = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let v6 = |port| SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port));
        assert_eq!(
            interleaved(&[v6(1), v6(1), v6(2), v4(3), v4(4), v4(5)]).collect::<Vec<_>>(),
            [v6(1), v4(3), v6(2), v4(4), v4(5)]
        );
        assert_eq!(
            interleaved(&[v4(1), v4(2), v6(3)]).collect::<Vec<_>>(),
            [v4(1), v6(3), v4(2)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_first_family_does_not_consume_the_entire_connection_deadline() {
        let first = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 8000));
        let second = SocketAddr::from(([127, 0, 0, 1], 8000));
        let start = tokio::time::Instant::now();
        let (lost, closed) = tokio::sync::oneshot::channel::<()>();
        let mut guard = Some(lost);
        let connect = |addr| {
            let guard = guard.take();
            async move {
                if addr == first {
                    let _guard = guard;
                    std::future::pending::<()>().await;
                }
                Ok(addr)
            }
        };
        let socket = stage(
            start + Duration::from_secs(1),
            DialStage::Connect,
            connect_candidates(&[first, second], connect),
        )
        .await
        .unwrap();
        assert_eq!(socket, second);
        assert_eq!(start.elapsed(), CONNECTION_ATTEMPT_DELAY);
        assert!(
            closed.await.is_err(),
            "losing socket should have been dropped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failure_accelerates_the_next_attempt_without_a_burst_or_a_new_budget() {
        let start = tokio::time::Instant::now();
        let candidates = [1, 2, 3].map(|port| SocketAddr::from(([127, 0, 0, 1], port)));
        let attempts = std::cell::Cell::new(0);
        let connect = |addr: SocketAddr| {
            attempts.set(attempts.get() + 1);
            async move {
                if addr.port() > 1 {
                    std::future::pending::<()>().await;
                }
                Err::<(), _>(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
            }
        };
        let deadline = start + MINIMUM_ATTEMPT_DELAY + CONNECTION_ATTEMPT_DELAY;
        let result = stage(
            deadline,
            DialStage::Connect,
            connect_candidates(&candidates, connect),
        )
        .await;
        assert!(matches!(
            result,
            Err(NetworkError::DialTimeout(DialStage::Connect))
        ));
        assert_eq!(attempts.get(), 2, "no new SYN at the original deadline");
        assert_eq!(tokio::time::Instant::now(), deadline);
    }

    /// Two IPv6 and three IPv4 records. Only the fifth is bound in the
    /// multi-interface case; a slow preferred family can still win instead.
    #[tokio::test(start_paused = true)]
    async fn a_full_dial_window_advances_and_preserves_both_family_leaders() {
        let v4 = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let v6 = |port| SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port));
        let addresses = [v6(1), v6(3), v4(2), v4(4), v4(5)];
        for winner in [5, 1, 2] {
            let start = tokio::time::Instant::now();
            let live = std::rc::Rc::new(());
            let started = std::cell::RefCell::new(Vec::new());
            let dial = |addr: SocketAddr| {
                let guard = live.clone();
                assert!(std::rc::Rc::strong_count(&live) - 1 <= MAX_PENDING_CONNECTS);
                started.borrow_mut().push(addr.port());
                async move {
                    let _open = guard;
                    if addr.port() != winner {
                        return std::future::pending().await;
                    }
                    if winner != 5 {
                        sleep_until(start + Duration::from_millis(1400)).await;
                    }
                    Ok(addr.port())
                }
            };
            let socket = stage(
                start + Duration::from_millis(1500),
                DialStage::Connect,
                connect_candidates(&addresses, dial),
            )
            .await
            .unwrap();
            assert_eq!(socket, winner);
            assert_eq!(*started.borrow(), [1, 2, 3, 4, 5]);
            assert_eq!(std::rc::Rc::strong_count(&live), 1, "retained socket");
            if winner == 5 {
                assert_eq!(start.elapsed(), CONNECTION_ATTEMPT_DELAY * 4);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_dials_share_a_deadline_when_only_the_fifth_address_is_reachable() {
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_secs(3);
        let addresses = [1, 2, 3, 4, 5].map(|port| SocketAddr::from(([127, 0, 0, 1], port)));
        for _ in 0..2 {
            let dial = |addr: SocketAddr| async move {
                if addr.port() < 5 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    return Err(std::io::ErrorKind::ConnectionRefused.into());
                }
                Ok(addr)
            };
            let winner = stage(
                deadline,
                DialStage::Connect,
                connect_candidates(&addresses, dial),
            )
            .await
            .unwrap();
            assert_eq!(winner, addresses[4]);
        }
        assert_eq!(start.elapsed(), CONNECTION_ATTEMPT_DELAY * 8);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_candidates_are_bounded_and_the_last_error_retains_its_stage() {
        let addresses: Vec<_> = (1..=12)
            .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
            .collect();
        let attempts = std::cell::Cell::new(0);
        let live = std::rc::Rc::new(());
        let start = tokio::time::Instant::now();
        let result = stage(
            start + Duration::from_secs(10),
            DialStage::Connect,
            connect_candidates(&addresses, |_| {
                attempts.set(attempts.get() + 1);
                let guard = live.clone();
                assert!(std::rc::Rc::strong_count(&live) - 1 <= MAX_PENDING_CONNECTS);
                async move {
                    let _open = guard;
                    std::future::pending::<std::io::Result<()>>().await
                }
            }),
        )
        .await;
        assert!(matches!(
            result,
            Err(NetworkError::DialTimeout(DialStage::Connect))
        ));
        assert_eq!(attempts.get(), addresses.len());
        assert_eq!(
            std::rc::Rc::strong_count(&live),
            1,
            "timed out with a retained socket"
        );
        let result = stage(
            tokio::time::Instant::now() + Duration::from_secs(5),
            DialStage::Connect,
            connect_candidates(&addresses, |addr| async move {
                Err::<(), _>(std::io::Error::from(if addr.port() == 12 {
                    std::io::ErrorKind::ConnectionRefused
                } else {
                    std::io::ErrorKind::AddrNotAvailable
                }))
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            result,
            NetworkError::Dial {
                stage: DialStage::Connect,
                ..
            }
        ));
        assert_eq!(
            yams_diagnostics::find_source::<std::io::Error>(&result)
                .unwrap()
                .kind(),
            std::io::ErrorKind::ConnectionRefused
        );
    }

    #[tokio::test(start_paused = true)]
    async fn setup_and_engine_timers_are_ordered_by_deadline_even_after_a_late_wakeup() {
        let start = tokio::time::Instant::now().into_std();
        let early = start + Duration::from_millis(50);
        let late = start + Duration::from_millis(100);
        tokio::time::advance(Duration::from_secs(1)).await;
        for engine in [None, Some(early), Some(late)] {
            assert!(matches!(
                wait_protocol_timer(engine, Some(early)).await,
                Err(NetworkError::DialTimeout(DialStage::Protocol))
            ));
        }
        wait_protocol_timer(Some(early), Some(late)).await.unwrap();
        wait_protocol_timer(Some(late), None).await.unwrap();
    }

    #[tokio::test]
    async fn deadline_includes_the_handshake_and_tap_follows_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let tls = crate::tls::test_support::unrelated_root();
        let mut tap = MemoryTap::new();
        // Wait for actual TLS traffic before advancing the clock. A short
        // wall-clock timeout could expire before connect on a busy runner,
        // leaving join! blocked on an accept that will never complete.
        let budget = Duration::from_secs(30);
        let client = Dialer::new(budget, Some(&tls));
        let (result, local) = {
            let mut dial = std::pin::pin!(client.connect("127.0.0.1", peer.port(), &mut tap));
            let (_socket, local) = tokio::select! {
                _ = &mut dial => panic!("dial completed before TLS handshake"),
                accepted = async {
                    let (mut socket, local) = listener.accept().await.unwrap();
                    let mut first_byte = [0];
                    tokio::io::AsyncReadExt::read_exact(&mut socket, &mut first_byte).await.unwrap();
                    (socket, local)
                } => accepted,
            };
            tokio::time::pause();
            tokio::time::advance(budget).await;
            (dial.await, local)
        };
        assert!(matches!(
            result,
            Err(NetworkError::DialTimeout(DialStage::Tls))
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
            Err(NetworkError::DialTimeout(DialStage::Resolve))
        ));
    }

    #[tokio::test]
    async fn unrepresentable_timeout_returns_invalid_timeout_not_dns_timeout() {
        let err = Dialer::new(Duration::MAX, None)
            .connect("127.0.0.1", 1, &mut NoopTap)
            .await;
        assert!(matches!(err, Err(NetworkError::InvalidTimeout)));
    }
}
