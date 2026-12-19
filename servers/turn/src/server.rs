//! Thin single-loop Tokio TURN Server (UDP 5-tuple demux & TCP Framed) without `connection`.

use std::{
    collections::HashMap,
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{SinkExt, StreamExt};
use iana_formats::protocol_numbers::ProtocolNumberStatic;
use observability::ObservabilityHub;
use server_utils::auth::SharedStunProvider;
use stun_server::auth::StunAuthenticator;
use tokio::task::{Id, JoinSet};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use turn_formats::message::{Message, MessageFramed};
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, log_task_exit};

use crate::{
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    pending::{RelayAddresses, Reservations},
    session::Session,
};

pub struct TurnServer {
    relays: RelayAddresses,
    reservations: Reservations,
    auth: Arc<StunAuthenticator>,
    obs_hub: ObservabilityHub,
}

impl TurnServer {
    pub fn new(ipv4: SocketAddrV4, ipv6: SocketAddrV6, auth: SharedStunProvider) -> Self {
        Self {
            relays: RelayAddresses { ipv4, ipv6 },
            reservations: Reservations::default(),
            auth: Arc::new(StunAuthenticator::new(auth)),
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn bind_udp(self, address: SocketAddr) -> TurnSessionResult<BoundTurnServer> {
        Ok(self.from_udp(UdpSocket::bind(address).await?))
    }
    pub async fn bind_tcp(self, address: SocketAddr) -> TurnSessionResult<BoundTurnServer> {
        Ok(self.from_tcp(TcpListener::bind(address).await?))
    }
    pub fn from_udp(self, socket: UdpSocket) -> BoundTurnServer {
        BoundTurnServer {
            config: self,
            listener: Listener::Udp(socket),
        }
    }
    pub fn from_tcp(self, listener: TcpListener) -> BoundTurnServer {
        BoundTurnServer {
            config: self,
            listener: Listener::Tcp(listener),
        }
    }
    async fn serve_udp(
        self,
        socket: UdpSocket,
        shutdown: CancellationToken,
    ) -> TurnSessionResult<()> {
        let socket = Arc::new(socket);
        let local_addr = socket.local_addr()?;
        let mut sessions = HashMap::new();
        let mut tasks = JoinSet::new();
        let mut failed_sessions = FailureCount::default();
        let mut overload = FailureCount::default();
        let mut generation = HashMap::<SocketAddr, Id>::new();
        let mut peers = HashMap::<Id, SocketAddr>::new();
        let mut recv_buf = vec![0u8; 65536];
        let mut cleanup = tokio::time::interval(Duration::from_secs(1));
        let result = loop {
            tokio::select! {
                biased;
                _=shutdown.cancelled()=>break Ok(()),
                Some(done)=tasks.join_next_with_id()=>{
                    let id = observe_udp_exit(done, &mut failed_sessions);
                    if let Some(peer)=peers.remove(&id) && generation.get(&peer)==Some(&id){
                        generation.remove(&peer);
                        sessions.remove(&peer);
                    }
                }
                _=cleanup.tick()=>self.reservations.expire(Instant::now()),
                received=socket.recv_from(&mut recv_buf)=>{
                    let (n,peer)=match received{Ok(pair)=>pair,Err(err)=>break Err(err.into())};
                    let Ok(msg)=Message::decode(&recv_buf[..n]) else{continue};
                    match try_dispatch_existing(&mut sessions,peer,&msg){
                        UdpDispatchDecision::Delivered=>continue,
                        UdpDispatchDecision::DroppedFull=>{
                            observability::counter!("yams_turn_dropped_total","reason"=>"queue_full").increment(1);
                            continue
                        }
                        UdpDispatchDecision::RemovedClosed|UdpDispatchDecision::NeedsNewSession=>{}
                    }
                    if tasks.len() >= 256 || peers.values().filter(|p| p.ip() == peer.ip()).count() >= 16 {
                        if let Some(count) = overload.record() {
                            tracing::warn!(operation = "turn.admission", code = "turn.capacity", count,
                                sessions = tasks.len(), "TURN session limit reached");
                        }
                        continue;
                    }
                    let Message::Stun(request) = msg else { continue };
                    if request.message_class() != stun_formats::header::MessageClass::Request {
                        continue;
                    }
                    let persistent = match request.message_method() {
                        stun_formats::methods::StunMethod::BINDING => false,
                        turn_formats::methods::ALLOCATE => true,
                        _ => continue,
                    };
                    let tuple = FiveTuple::new(iana_formats::protocol_numbers::UDP::PROTOCOL, local_addr, peer);
                    let (in_tx, in_rx) = mpsc::channel(32);
                    let (out_tx, mut out_rx) = mpsc::channel(32);
                    let mut session = Session::new(tuple, self.auth.clone(), self.relays, self.reservations.clone(), out_tx, in_rx)
                        .with_observability(self.obs_hub.clone());
                    let socket = socket.clone();
                    let task = tasks.spawn(async move {
                        let Some(reply) = session.process_message(&request).await? else {
                            return Ok(());
                        };
                        send_udp_reply(&socket, peer, reply.into()).await?;
                        // Challenges and rejections own no allocation after the reply.
                        if !session.has_allocations() {
                            return Ok(());
                        }
                        let writer = async {
                            let mut dropped = FailureCount::default();
                            while let Some(message) = out_rx.recv().await {
                                if let Err(error) = send_udp_reply(&socket, peer, message).await
                                    && let Some(count) = dropped.record()
                                {
                                    log_failure!(WARN, "turn.udp.write", &error, error.diagnostic_or("turn.udp"),
                                        "TURN datagram dropped", count = count);
                                }
                            }
                        };
                        let (outcome, ()) = tokio::join!(session.run(), writer);
                        outcome
                    });
                    peers.insert(task.id(), peer);
                    // Standalone Binding never reserves a persistent route.
                    if persistent {
                        generation.insert(peer, task.id());
                        sessions.insert(peer, in_tx);
                    }
                }
            }
        };
        tasks.abort_all();
        while let Some(done) = tasks.join_next_with_id().await {
            observe_udp_exit(done, &mut failed_sessions);
        }
        result
    }
    async fn serve_tcp(
        self,
        listener: TcpListener,
        stop: CancellationToken,
    ) -> TurnSessionResult<()> {
        let local_addr = listener.local_addr()?;
        let capacity = Arc::new(tokio::sync::Semaphore::new(256));
        let reservations = self.reservations.clone();
        let sessions = server_utils::tcp::serve_tcp(
            listener,
            stop,
            move |socket, peer, shutdown| {
                let permit = capacity.clone().try_acquire_owned();
                let session = handle_tcp_session(
                    socket,
                    FiveTuple::new(
                        iana_formats::protocol_numbers::TCP::PROTOCOL,
                        local_addr,
                        peer,
                    ),
                    self.relays,
                    self.reservations.clone(),
                    self.auth.clone(),
                    self.obs_hub.clone(),
                );
                async move {
                    let Ok(_permit) = permit else { return };
                    tokio::select! {
                        _ = shutdown.cancelled() => {}
                        result = session => if let Err(error) = result {
                            if matches!(error, TurnSessionError::Read(_)) {
                                log_failure!(DEBUG, "turn.tcp.session", &error, error.diagnostic_or("turn.session"),
                                    "TURN connection ended", ipv6 = peer.is_ipv6());
                            } else {
                                log_failure!(WARN, "turn.tcp.session", &error, error.diagnostic_or("turn.session"),
                                    "TURN session failed", ipv6 = peer.is_ipv6());
                            }
                        }
                    }
                }
            },
        );
        tokio::pin!(sessions);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {result=&mut sessions=>return Ok(result?),_=tick.tick()=>reservations.expire(Instant::now())}
        }
    }
}

fn observe_udp_exit(
    done: Result<(Id, TurnSessionResult<()>), tokio::task::JoinError>,
    failed: &mut FailureCount,
) -> Id {
    match done {
        Ok((id, result)) => {
            if let Err(error) = result
                && let Some(count) = failed.record()
            {
                log_failure!(
                    WARN,
                    "turn.udp.session",
                    &error,
                    error.diagnostic_or("turn.session"),
                    "TURN session failed",
                    task_id = tracing::field::display(id),
                    count = count
                );
            }
            id
        }
        Err(error) => {
            if !error.is_cancelled() {
                log_task_exit!("turn.udp.session", &error);
            }
            error.id()
        }
    }
}

async fn send_udp_reply(
    socket: &UdpSocket,
    peer: SocketAddr,
    message: Message,
) -> TurnSessionResult<()> {
    let bytes = message.encode().ctx(TurnSessionError::Framing, |e| {
        frame!("turn.udp.encode").with_reason(e.diagnostic())
    })?;
    socket
        .send_to(&bytes, peer)
        .await
        .ctx(TurnSessionError::Io, |e| {
            frame!("turn.udp.send", bytes = bytes.len(), ipv6 = peer.is_ipv6())
                .with_reason(e.diagnostic())
        })?;
    Ok(())
}

enum Listener {
    Tcp(TcpListener),
    Udp(UdpSocket),
}
pub struct BoundTurnServer {
    config: TurnServer,
    listener: Listener,
}
impl BoundTurnServer {
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match &self.listener {
            Listener::Udp(socket) => socket.local_addr(),
            Listener::Tcp(listener) => listener.local_addr(),
        }
    }
    pub async fn serve(self, shutdown: CancellationToken) -> TurnSessionResult<()> {
        match self.listener {
            Listener::Udp(socket) => self.config.serve_udp(socket, shutdown).await,
            Listener::Tcp(listener) => self.config.serve_tcp(listener, shutdown).await,
        }
    }
}

async fn handle_tcp_session(
    stream: TcpStream,
    tuple: FiveTuple,
    addresses: RelayAddresses,
    reservations: Reservations,
    auth: Arc<StunAuthenticator>,
    obs_hub: ObservabilityHub,
) -> TurnSessionResult<()> {
    let (in_tx, in_rx) = mpsc::channel(32);
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(32);
    let session = Session::new(tuple, auth, addresses, reservations, out_tx, in_rx)
        .with_observability(obs_hub);
    let (mut sink, mut source) = Framed::new(stream, MessageFramed).split();
    let reader = async move {
        const IDLE: Duration = Duration::from_secs(120);
        while let Some(message) =
            tokio::time::timeout(IDLE, source.next())
                .await
                .ctx(TurnSessionError::Read, |_| {
                    frame!("turn.tcp.read", timeout_s = IDLE.as_secs())
                        .with_reason(yams_diagnostics::reason!("turn.idle_timeout"))
                })?
        {
            let message = message.ctx(TurnSessionError::Read, |e| {
                frame!("turn.tcp.read").with_reason(e.diagnostic())
            })?;
            // The session has already exited and owns the reason.
            if in_tx.send(message).await.is_err() {
                break;
            }
        }
        Ok(())
    };
    let writer = async move {
        const WRITE: Duration = Duration::from_secs(5);
        while let Some(message) = out_rx.recv().await {
            tokio::time::timeout(WRITE, sink.send(message))
                .await
                .ctx(TurnSessionError::Timeout, |_| {
                    frame!("turn.tcp.write", timeout_s = WRITE.as_secs())
                })?
                .ctx(TurnSessionError::Framing, |e| {
                    frame!("turn.tcp.write").with_reason(e.diagnostic())
                })?;
        }
        Ok(())
    };
    drive_tcp(reader, session.run(), writer).await
}

/// EOF and deallocation can both leave the final reply queued. Drain to
/// one absolute deadline while retaining the first observed failure.
async fn drive_tcp(
    reader: impl Future<Output = TurnSessionResult<()>>,
    session: impl Future<Output = TurnSessionResult<()>>,
    writer: impl Future<Output = TurnSessionResult<()>>,
) -> TurnSessionResult<()> {
    const DRAIN: Duration = Duration::from_secs(5);
    tokio::pin!(reader, session, writer);
    let mut first = Ok(());
    let mut reading = true;
    let mut running = true;
    let mut deadline = None;
    loop {
        let progress = async {
            tokio::select! {
                biased;
                result = &mut session, if running => {
                    running = false;
                    reading = false;
                    (false, result)
                }
                result = &mut writer => (true, result),
                result = &mut reader, if reading => {
                    reading = false;
                    (false, result)
                }
            }
        };
        let (finished, result) = match deadline {
            None => progress.await,
            Some(at) => match tokio::time::timeout_at(at, progress)
                .await
                .ctx(TurnSessionError::Timeout, |_| {
                    frame!("turn.tcp.drain", timeout_s = DRAIN.as_secs())
                }) {
                Ok(step) => step,
                Err(error) => (true, Err(error)),
            },
        };
        if let Err(error) = result {
            if first.is_ok() {
                first = Err(error);
            } else {
                log_failure!(
                    WARN,
                    "turn.tcp.drain",
                    &error,
                    error.diagnostic_or("turn.drain"),
                    "Additional TURN failure during shutdown"
                );
            }
        }
        if finished {
            return first;
        }
        deadline.get_or_insert_with(|| tokio::time::Instant::now() + DRAIN);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UdpDispatchDecision {
    Delivered,
    DroppedFull,
    RemovedClosed,
    NeedsNewSession,
}

fn try_dispatch_existing(
    sessions: &mut HashMap<SocketAddr, mpsc::Sender<Message>>,
    remote_addr: SocketAddr,
    msg: &Message,
) -> UdpDispatchDecision {
    let Some(tx) = sessions.get(&remote_addr) else {
        return UdpDispatchDecision::NeedsNewSession;
    };
    match tx.try_send(msg.clone()) {
        Ok(()) => UdpDispatchDecision::Delivered,
        Err(mpsc::error::TrySendError::Full(_)) => UdpDispatchDecision::DroppedFull,
        Err(mpsc::error::TrySendError::Closed(_)) => {
            sessions.remove(&remote_addr);
            UdpDispatchDecision::RemovedClosed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[tokio::test(start_paused = true)]
    async fn tcp_drain_is_bounded_and_preserves_a_prior_error() {
        use std::future::pending;
        use std::io;
        let error = drive_tcp(async { Ok(()) }, pending(), pending())
            .await
            .unwrap_err();
        assert!(matches!(error, TurnSessionError::Timeout(_)));
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&error).frames()[0].operation(),
            "turn.tcp.drain"
        );
        assert!(yams_diagnostics::find_source::<tokio::time::error::Elapsed>(&error).is_some());

        let error = drive_tcp(
            async { Err(io::Error::from(io::ErrorKind::ConnectionReset).into()) },
            pending(),
            pending(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, TurnSessionError::Io(_)));
        assert_eq!(
            yams_diagnostics::find_source::<io::Error>(&error)
                .unwrap()
                .kind(),
            io::ErrorKind::ConnectionReset
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_half_close_still_drains_the_last_response() {
        use std::cell::Cell;
        let flushed = Cell::new(false);
        drive_tcp(
            async { Ok(()) },
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(())
            },
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                flushed.set(true);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert!(flushed.get());
    }

    #[test]
    fn udp_dispatch_full_retains_live_session_and_closed_removes_stale_entry() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 40000));
        let msg = Message::ChannelData(turn_formats::channel_data::ChannelData {
            channel_number: 0x4000,
            length: 0,
            application_data: Vec::new(),
        });

        // Unknown peer needs a new session
        let mut sessions = HashMap::new();
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::NeedsNewSession
        );

        // Full channel must keep the existing session entry intact
        let (tx, mut rx) = mpsc::channel(1);
        sessions.insert(addr, tx);
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::Delivered
        );
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::DroppedFull
        );
        assert!(sessions.contains_key(&addr));
        assert!(rx.try_recv().is_ok());

        // Closed channel removes stale entry and reports teardown without rebuilding immediately
        drop(rx);
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::RemovedClosed
        );
        assert!(!sessions.contains_key(&addr));
    }
}
