//! RFC 6062 TURN-TCP relay allocation and pending `CONNECTION-BIND` registry.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use iana_formats::address_family::AddressFamily;
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream},
    sync::mpsc,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use utils::random::random_u32;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, log_task_exit};

use crate::{
    allocation::{AllocationCommand, AllocationEvent},
    allocation_engine::{RelayPeerPolicy, TurnAllocationEngine},
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    obs::TurnAllocationObs,
};

const PENDING_BIND_LIFETIME: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PENDING_PER_SERVER: usize = 256;
const MAX_PEERS_PER_ALLOCATION: usize = 32;

/// Drop guard removing a peer address from an allocation's active set once the
/// pending entry expires, fails, or its spliced connection ends.
pub(crate) struct ActivePeerGuard {
    peers: Arc<Mutex<HashSet<SocketAddr>>>,
    peer_addr: SocketAddr,
}

impl Drop for ActivePeerGuard {
    fn drop(&mut self) {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.peer_addr);
    }
}

pub(crate) struct PendingTcpEntry {
    pub(crate) username: Option<String>,
    pub(crate) client_ip: IpAddr,
    pub(crate) control_local_addr: SocketAddr,
    pub(crate) peer_stream: TcpStream,
    pub(crate) cancel: CancellationToken,
    pub(crate) expires_at: Instant,
    pub(crate) _peer_guard: ActivePeerGuard,
}

#[derive(Clone, Default)]
pub(crate) struct PendingTcpConnections(Arc<Mutex<HashMap<u32, PendingTcpEntry>>>);

impl PendingTcpConnections {
    pub(crate) fn expire(&self, now: Instant) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, entry| now < entry.expires_at && !entry.cancel.is_cancelled());
    }

    pub(crate) fn remove(&self, cid: u32) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&cid);
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(
        &self,
        username: Option<String>,
        client_ip: IpAddr,
        control_local_addr: SocketAddr,
        peer_stream: TcpStream,
        cancel: CancellationToken,
        peer_guard: ActivePeerGuard,
    ) -> TurnSessionResult<u32> {
        let now = Instant::now();
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, entry| now < entry.expires_at && !entry.cancel.is_cancelled());
        if map.len() >= MAX_PENDING_PER_SERVER {
            return Err(TurnSessionError::InsufficientCapacity);
        }
        for _ in 0..32 {
            let cid = random_u32();
            if cid == 0 || map.contains_key(&cid) {
                continue;
            }
            map.insert(
                cid,
                PendingTcpEntry {
                    username,
                    client_ip,
                    control_local_addr,
                    peer_stream,
                    cancel,
                    expires_at: now + PENDING_BIND_LIFETIME,
                    _peer_guard: peer_guard,
                },
            );
            return Ok(cid);
        }
        Err(TurnSessionError::InsufficientCapacity)
    }

    pub(crate) fn claim(
        &self,
        cid: u32,
        username: Option<&str>,
        control_local_addr: SocketAddr,
        client_ip: IpAddr,
    ) -> TurnSessionResult<PendingTcpEntry> {
        let now = Instant::now();
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(&cid) else {
            return Err(TurnSessionError::InvalidAllocate);
        };
        if now >= entry.expires_at || entry.cancel.is_cancelled() {
            map.remove(&cid);
            return Err(TurnSessionError::InvalidAllocate);
        }
        // Return a uniform 400 Bad Request across all mismatch branches to avoid a CONNECTION-ID oracle.
        if entry.control_local_addr != control_local_addr
            || entry.client_ip != client_ip
            || entry.username.as_deref() != username
        {
            return Err(TurnSessionError::InvalidAllocate);
        }
        Ok(map.remove(&cid).expect("checked present"))
    }
}

pub(crate) struct TcpAllocation {
    fivetuple: FiveTuple,
    username: Option<String>,
    engine: TurnAllocationEngine,
    listener: TcpListener,
    active_peers: Arc<Mutex<HashSet<SocketAddr>>>,
    pending: PendingTcpConnections,
    obs: TurnAllocationObs,
    cancel: CancellationToken,
}

impl Drop for TcpAllocation {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl TcpAllocation {
    pub(crate) fn bind(
        fivetuple: FiveTuple,
        username: Option<String>,
        relay_ip: IpAddr,
        lifetime: Duration,
        peer_policy: RelayPeerPolicy,
        pending: PendingTcpConnections,
    ) -> TurnSessionResult<Self> {
        let bind_addr = SocketAddr::new(relay_ip, 0);
        let socket = if relay_ip.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }
        .ctx(TurnSessionError::BindRelay, |e| {
            frame!("turn.tcp_relay.socket").with_reason(e.diagnostic())
        })?;
        socket.set_reuseaddr(true).ok();
        socket
            .bind(bind_addr)
            .ctx(TurnSessionError::BindRelay, |e| {
                frame!("turn.tcp_relay.bind", ipv6 = relay_ip.is_ipv6()).with_reason(e.diagnostic())
            })?;
        let listener = socket.listen(32).ctx(TurnSessionError::BindRelay, |e| {
            frame!("turn.tcp_relay.listen").with_reason(e.diagnostic())
        })?;
        let relayed_addr = listener
            .local_addr()
            .ctx(TurnSessionError::BindRelay, |e| {
                frame!("turn.tcp_relay.local_addr").with_reason(e.diagnostic())
            })?;
        Ok(Self {
            fivetuple,
            username,
            engine: TurnAllocationEngine::new(relayed_addr, Instant::now() + lifetime)
                .with_peer_policy(peer_policy),
            listener,
            active_peers: Arc::new(Mutex::new(HashSet::new())),
            pending,
            obs: TurnAllocationObs::noop(),
            cancel: CancellationToken::new(),
        })
    }

    pub(crate) fn with_observability(mut self, obs: TurnAllocationObs) -> Self {
        self.obs = obs;
        self
    }

    pub(crate) fn five_tuple(&self) -> &FiveTuple {
        &self.fivetuple
    }

    pub(crate) fn current_expiry(&self) -> Instant {
        self.engine.expiry()
    }

    pub(crate) fn relayed_transport_address(&self) -> SocketAddr {
        self.engine.relayed_addr()
    }

    pub(crate) fn family(&self) -> AddressFamily {
        iana_formats::address_family::for_address(&self.engine.relayed_addr())
    }

    pub(crate) async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<AllocationCommand>,
        event_tx: mpsc::Sender<AllocationEvent>,
    ) -> TurnSessionResult<()> {
        let mut dials = JoinSet::new();
        let mut attempt_drops = FailureCount::default();
        let client_ip = self.fivetuple.remote_addr().ip();
        loop {
            let now = Instant::now();
            if self.engine.is_expired(now) {
                break;
            }
            if self.engine.prune_expired(now) {
                self.obs.on_sub_tables_pruned(
                    self.engine.permissions(),
                    self.engine.channel_bindings(),
                );
            }
            let expiry = tokio::time::Instant::from_std(self.engine.next_timeout());
            tokio::select! {
                _ = tokio::time::sleep_until(expiry) => {
                    let now = Instant::now();
                    if self.engine.prune_expired(now) {
                        self.obs.on_sub_tables_pruned(
                            self.engine.permissions(),
                            self.engine.channel_bindings(),
                        );
                    }
                    if self.engine.is_expired(now) {
                        break;
                    }
                }
                Some(joined) = dials.join_next(), if !dials.is_empty() => {
                    if let Err(err) = joined
                        && !err.is_cancelled()
                    {
                        log_task_exit!("turn.tcp_relay.connect", &err);
                    }
                }
                accepted = self.listener.accept() => {
                    let (peer_stream, peer_addr) = match accepted {
                        Ok(pair) => pair,
                        Err(err) => {
                            log_failure!(DEBUG, "turn.tcp_relay.accept", &err,
                                err.diagnostic_or("turn.tcp_accept"),
                                "TURN TCP relay accept failed");
                            continue;
                        }
                    };
                    let now = Instant::now();
                    if !self.engine.is_peer_addr_permitted(now, peer_addr) {
                        self.obs.on_unauthorized_peer(peer_addr);
                        continue;
                    }
                    let guard = {
                        let mut peers = self.active_peers.lock().unwrap_or_else(|e| e.into_inner());
                        if peers.len() >= MAX_PEERS_PER_ALLOCATION || !peers.insert(peer_addr) {
                            continue;
                        }
                        ActivePeerGuard {
                            peers: self.active_peers.clone(),
                            peer_addr,
                        }
                    };
                    if let Ok(connection_id) = self.pending.insert(
                        self.username.clone(),
                        client_ip,
                        self.fivetuple.local_addr(),
                        peer_stream,
                        self.cancel.child_token(),
                        guard,
                    ) && let Err(err) = event_tx.try_send(AllocationEvent::ConnectionAttempt {
                        connection_id,
                        peer_addr,
                    }) {
                        self.pending.remove(connection_id);
                        if let Some(count) = attempt_drops.record() {
                            tracing::warn!(
                                operation = "turn.tcp_relay.attempt",
                                code = "queue.full",
                                count,
                                closed = matches!(err, mpsc::error::TrySendError::Closed(_)),
                                "Dropped pending TURN-TCP connection attempt"
                            );
                        }
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    let now = Instant::now();
                    match cmd {
                        AllocationCommand::CreatePermission { peer_ips, result_tx } => {
                            let res = self.engine.create_permissions(now, &peer_ips);
                            if res.is_ok() {
                                let csv: String = peer_ips
                                    .iter()
                                    .map(|ip| ip.to_string())
                                    .collect::<Vec<_>>()
                                    .join(",");
                                self.obs.on_permission_created(
                                    &csv,
                                    self.engine.permissions(),
                                    self.engine.channel_bindings(),
                                );
                            }
                            let _ = result_tx.send(res);
                        }
                        AllocationCommand::CreateChannelBinding { result_tx, .. } => {
                            let _ = result_tx.send(Err(TurnSessionError::InvalidAllocate));
                        }
                        AllocationCommand::Send { .. } | AllocationCommand::ChannelData(_) => {}
                        AllocationCommand::Refresh { lifetime, result_tx, .. } => {
                            let granted = self.engine.refresh(now, lifetime);
                            self.obs.on_refreshed(self.engine.expiry(), granted);
                            let _ = result_tx.send(Ok(granted));
                            if granted.is_zero() {
                                break;
                            }
                        }
                        AllocationCommand::Connect { peer_addr, result_tx } => {
                            if !self.engine.peer_policy().check_addr(peer_addr)
                                || !self.engine.is_peer_permitted(now, peer_addr.ip())
                            {
                                self.obs.on_unauthorized_peer(peer_addr);
                                let _ = result_tx.send(Err(TurnSessionError::Forbidden));
                                continue;
                            }
                            let guard = {
                                let mut peers = self.active_peers.lock().unwrap_or_else(|e| e.into_inner());
                                if peers.contains(&peer_addr) {
                                    let _ = result_tx.send(Err(TurnSessionError::ConnectionAlreadyExists));
                                    continue;
                                }
                                if peers.len() >= MAX_PEERS_PER_ALLOCATION {
                                    let _ = result_tx.send(Err(TurnSessionError::InsufficientCapacity));
                                    continue;
                                }
                                peers.insert(peer_addr);
                                ActivePeerGuard {
                                    peers: self.active_peers.clone(),
                                    peer_addr,
                                }
                            };
                            let relay_ip = self.engine.relayed_addr().ip();
                            let pending = self.pending.clone();
                            let username = self.username.clone();
                            let control_local_addr = self.fivetuple.local_addr();
                            let cancel = self.cancel.child_token();
                            dials.spawn(async move {
                                let connect_res = tokio::time::timeout(CONNECT_TIMEOUT, async {
                                    let sock = if peer_addr.is_ipv4() {
                                        TcpSocket::new_v4()?
                                    } else {
                                        TcpSocket::new_v6()?
                                    };
                                    sock.bind(SocketAddr::new(relay_ip, 0))?;
                                    sock.connect(peer_addr).await
                                })
                                .await;
                                let stream = match connect_res {
                                    Ok(Ok(s)) => s,
                                    _ => {
                                        drop(guard);
                                        let _ = result_tx.send(Err(TurnSessionError::ConnectionTimeoutOrFailure));
                                        return;
                                    }
                                };
                                let res = pending.insert(username, client_ip, control_local_addr, stream, cancel, guard);
                                let _ = result_tx.send(res);
                            });
                        }
                    }
                }
            }
        }
        self.cancel.cancel();
        dials.abort_all();
        while let Some(res) = dials.join_next().await {
            if let Err(err) = res
                && !err.is_cancelled()
            {
                log_task_exit!("turn.tcp_relay.connect", &err);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn claim_verifies_client_ip_and_returns_uniform_400_without_oracle() {
        let pending = PendingTcpConnections::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let client_stream = TcpStream::connect(peer_addr).await.unwrap();
        let _server_side = accept.await.unwrap();

        let peers = Arc::new(Mutex::new(HashSet::from([peer_addr])));
        let guard = ActivePeerGuard {
            peers: peers.clone(),
            peer_addr,
        };
        let control_local: SocketAddr = "127.0.0.1:3478".parse().unwrap();
        let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
        let other_ip: IpAddr = "127.0.0.2".parse().unwrap();
        let cid = pending
            .insert(
                Some("alice".into()),
                client_ip,
                control_local,
                client_stream,
                CancellationToken::new(),
                guard,
            )
            .unwrap();

        // Missing, wrong username, wrong client_ip, and wrong control_local_addr all return InvalidAllocate (400).
        for err in [
            pending
                .claim(cid.wrapping_add(1), Some("alice"), control_local, client_ip)
                .err()
                .unwrap(),
            pending
                .claim(cid, Some("bob"), control_local, client_ip)
                .err()
                .unwrap(),
            pending
                .claim(cid, Some("alice"), control_local, other_ip)
                .err()
                .unwrap(),
            pending
                .claim(
                    cid,
                    Some("alice"),
                    "127.0.0.1:3479".parse().unwrap(),
                    client_ip,
                )
                .err()
                .unwrap(),
        ] {
            assert!(matches!(err, TurnSessionError::InvalidAllocate), "{err:?}");
        }

        // Exact match succeeds; remove() releases ActivePeerGuard.
        let entry = pending
            .claim(cid, Some("alice"), control_local, client_ip)
            .unwrap();
        assert!(peers.lock().unwrap().contains(&peer_addr));
        drop(entry);
        assert!(!peers.lock().unwrap().contains(&peer_addr));

        // Removing a pending entry directly releases ActivePeerGuard too.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p2 = listener2.local_addr().unwrap();
        let accept2 = tokio::spawn(async move { listener2.accept().await.unwrap().0 });
        let s2 = TcpStream::connect(p2).await.unwrap();
        let _srv2 = accept2.await.unwrap();
        peers.lock().unwrap().insert(p2);
        let guard2 = ActivePeerGuard {
            peers: peers.clone(),
            peer_addr: p2,
        };
        let cid2 = pending
            .insert(
                Some("alice".into()),
                client_ip,
                control_local,
                s2,
                CancellationToken::new(),
                guard2,
            )
            .unwrap();
        pending.remove(cid2);
        assert!(!peers.lock().unwrap().contains(&p2));
    }

    #[tokio::test]
    async fn claim_and_expire_reject_and_evict_cancelled_entries() {
        let pending = PendingTcpConnections::default();
        let peers = Arc::new(Mutex::new(HashSet::new()));
        let control_local: SocketAddr = "127.0.0.1:3478".parse().unwrap();
        let client_ip: IpAddr = "127.0.0.1".parse().unwrap();

        let make_conn = || async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer_addr = listener.local_addr().unwrap();
            let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
            let stream = TcpStream::connect(peer_addr).await.unwrap();
            let _srv = accept.await.unwrap();
            peers.lock().unwrap().insert(peer_addr);
            let guard = ActivePeerGuard {
                peers: peers.clone(),
                peer_addr,
            };
            (stream, peer_addr, guard)
        };

        let (s1, p1, g1) = make_conn().await;
        let cancel1 = CancellationToken::new();
        let cid1 = pending
            .insert(
                Some("alice".into()),
                client_ip,
                control_local,
                s1,
                cancel1.clone(),
                g1,
            )
            .unwrap();
        cancel1.cancel();
        let err = pending
            .claim(cid1, Some("alice"), control_local, client_ip)
            .err()
            .unwrap();
        assert!(matches!(err, TurnSessionError::InvalidAllocate));
        assert!(!peers.lock().unwrap().contains(&p1));
        assert!(pending.0.lock().unwrap().is_empty());

        let (s2, p2, g2) = make_conn().await;
        let cancel2 = CancellationToken::new();
        let _cid2 = pending
            .insert(
                Some("alice".into()),
                client_ip,
                control_local,
                s2,
                cancel2.clone(),
                g2,
            )
            .unwrap();
        cancel2.cancel();
        pending.expire(Instant::now());
        assert!(!peers.lock().unwrap().contains(&p2));
        assert!(pending.0.lock().unwrap().is_empty());
    }
}
