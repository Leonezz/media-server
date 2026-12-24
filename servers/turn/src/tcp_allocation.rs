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
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, log_task_exit};

use crate::{
    allocation::{AllocationCommand, AllocationEvent},
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
};

const PERMISSION_LIFETIME: Duration = Duration::from_secs(300);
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
            .retain(|_, entry| now < entry.expires_at);
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(
        &self,
        username: Option<String>,
        control_local_addr: SocketAddr,
        peer_stream: TcpStream,
        cancel: CancellationToken,
        peer_guard: ActivePeerGuard,
    ) -> TurnSessionResult<u32> {
        let now = Instant::now();
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, entry| now < entry.expires_at);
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
    ) -> TurnSessionResult<PendingTcpEntry> {
        let now = Instant::now();
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(&cid) else {
            return Err(TurnSessionError::InvalidAllocate);
        };
        if now >= entry.expires_at {
            map.remove(&cid);
            return Err(TurnSessionError::InvalidAllocate);
        }
        if entry.control_local_addr != control_local_addr {
            return Err(TurnSessionError::InvalidAllocate);
        }
        if entry.username.as_deref() != username {
            return Err(TurnSessionError::WrongCredentials);
        }
        Ok(map.remove(&cid).expect("checked present"))
    }
}

pub(crate) struct TcpAllocation {
    fivetuple: FiveTuple,
    username: Option<String>,
    relayed_addr: SocketAddr,
    listener: TcpListener,
    expires_at: Instant,
    permissions: HashMap<IpAddr, Instant>,
    active_peers: Arc<Mutex<HashSet<SocketAddr>>>,
    pending: PendingTcpConnections,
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
            relayed_addr,
            listener,
            expires_at: Instant::now() + lifetime,
            permissions: HashMap::new(),
            active_peers: Arc::new(Mutex::new(HashSet::new())),
            pending,
            cancel: CancellationToken::new(),
        })
    }

    pub(crate) fn relayed_transport_address(&self) -> SocketAddr {
        self.relayed_addr
    }

    pub(crate) fn family(&self) -> AddressFamily {
        iana_formats::address_family::for_address(&self.relayed_addr)
    }

    pub(crate) async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<AllocationCommand>,
        event_tx: mpsc::Sender<AllocationEvent>,
    ) -> TurnSessionResult<()> {
        let mut dials = JoinSet::new();
        loop {
            let now = Instant::now();
            if now >= self.expires_at {
                break;
            }
            self.permissions.retain(|_, exp| now < *exp);
            let expiry = tokio::time::Instant::from_std(self.expires_at);
            tokio::select! {
                _ = tokio::time::sleep_until(expiry) => break,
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
                    if self.permissions.get(&peer_addr.ip()).is_none_or(|exp| now >= *exp) {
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
                        self.fivetuple.local_addr(),
                        peer_stream,
                        self.cancel.child_token(),
                        guard,
                    ) {
                        let _ = event_tx.try_send(AllocationEvent::ConnectionAttempt {
                            connection_id,
                            peer_addr,
                        });
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    match cmd {
                        AllocationCommand::CreatePermission { peer_ips, result_tx } => {
                            let exp = Instant::now() + PERMISSION_LIFETIME;
                            for ip in peer_ips {
                                self.permissions.insert(ip, exp);
                            }
                            let _ = result_tx.send(Ok(()));
                        }
                        AllocationCommand::CreateChannelBinding { result_tx, .. } => {
                            let _ = result_tx.send(Err(TurnSessionError::InvalidAllocate));
                        }
                        AllocationCommand::Send { .. } | AllocationCommand::ChannelData(_) => {}
                        AllocationCommand::Refresh { lifetime, result_tx, .. } => {
                            let granted = lifetime.unwrap_or(Duration::from_secs(600))
                                .min(Duration::from_secs(3600));
                            if granted.is_zero() {
                                let _ = result_tx.send(Ok(Duration::ZERO));
                                break;
                            }
                            self.expires_at = Instant::now() + granted;
                            let _ = result_tx.send(Ok(granted));
                        }
                        AllocationCommand::Connect { peer_addr, result_tx } => {
                            let now = Instant::now();
                            if self.permissions.get(&peer_addr.ip()).is_none_or(|exp| now >= *exp) {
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
                            let relay_ip = self.relayed_addr.ip();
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
                                let res = pending.insert(username, control_local_addr, stream, cancel, guard);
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
