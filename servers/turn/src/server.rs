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
use tokio::task::{Id, JoinSet};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use turn_formats::message::{Message, MessageFramed};

use crate::{
    errors::TurnSessionResult,
    five_tuple::FiveTuple,
    pending::{RelayAddresses, Reservations},
    session::Session,
};

pub struct TurnServer {
    relays: RelayAddresses,
    reservations: Reservations,
    auth: SharedStunProvider,
    obs_hub: ObservabilityHub,
}

impl TurnServer {
    pub fn new(ipv4: SocketAddrV4, ipv6: SocketAddrV6, auth: SharedStunProvider) -> Self {
        Self {
            relays: RelayAddresses { ipv4, ipv6 },
            reservations: Reservations::default(),
            auth,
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
        let mut generation = HashMap::<SocketAddr, Id>::new();
        let mut peers = HashMap::<Id, SocketAddr>::new();
        let mut recv_buf = vec![0u8; 65536];
        let mut cleanup = tokio::time::interval(Duration::from_secs(1));
        let result = loop {
            tokio::select! {
                biased;
                _=shutdown.cancelled()=>break Ok(()),
                Some(done)=tasks.join_next_with_id()=>{
                    let id=match done{Ok((id,()))=>id,Err(err)=>err.id()};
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
                    if tasks.len()>=256 || peers.values().filter(|p|p.ip()==peer.ip()).count()>=16 {continue;}
                    let Message::Stun(ref request)=msg else{continue};
                    if request.message_class()!=stun_formats::header::MessageClass::Request {continue;}
                    let tuple=FiveTuple::new(iana_formats::protocol_numbers::UDP::PROTOCOL,local_addr,peer);
                    let (in_tx,in_rx)=mpsc::channel(32);
                    let (out_tx,mut out_rx)=mpsc::channel(32);
                    let mut session=Session::new(tuple,self.auth.clone(),self.relays,self.reservations.clone(),out_tx,in_rx)
                        .with_observability(self.obs_hub.clone());
                    let socket=socket.clone();
                    if request.message_method()==stun_formats::methods::StunMethod::BINDING{
                        // A standalone Binding transaction never reserves a persistent route.
                        let Message::Stun(request)=msg else{unreachable!()};
                        let task=tasks.spawn(async move{
                            if let Ok(Some(response))=session.process_message(&request).await && let Ok(bytes)=response.encode(){
                                let _=socket.send_to(&bytes,peer).await;
                            }
                        });
                        peers.insert(task.id(),peer);
                        continue;
                    }
                    if request.message_method()!=turn_formats::methods::ALLOCATE{continue;}
                    let Message::Stun(request) = msg else { unreachable!() };
                    let task=tasks.spawn(async move{
                        // A challenge or rejected UDP request owns no state. Release
                        // its route as soon as the transaction has replied.
                        let Ok(Some(reply))=session.process_message(&request).await else{return};
                        let Ok(bytes)=reply.encode() else{return};
                        if socket.send_to(&bytes,peer).await.is_err() || !session.has_allocations() {return;}
                        let writer=async {
                            while let Some(message)=out_rx.recv().await{
                                if let Ok(bytes)=message.encode(){
                                    let _=socket.send_to(&bytes,peer).await;
                                }
                            }
                        };
                        let (outcome,())=tokio::join!(session.run(),writer);
                        if let Err(error)=outcome{tracing::debug!(%error,%peer,"TURN UDP session ended");}
                    });
                    generation.insert(peer,task.id());
                    peers.insert(task.id(),peer);
                    sessions.insert(peer,in_tx);
                }
            }
        };
        tasks.shutdown().await;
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
        let sessions =
            server_utils::tcp::serve_tcp(listener, stop, move |socket, peer, shutdown| {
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
                    tokio::select! {_=shutdown.cancelled()=>{},_=session=>{}}
                }
            });
        tokio::pin!(sessions);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {result=&mut sessions=>return Ok(result?),_=tick.tick()=>reservations.expire(Instant::now())}
        }
    }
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
    auth: SharedStunProvider,
    obs_hub: ObservabilityHub,
) {
    let (in_tx, in_rx) = mpsc::channel(32);
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(32);
    let session = Session::new(tuple, auth, addresses, reservations, out_tx, in_rx)
        .with_observability(obs_hub);
    let (mut sink, mut source) = Framed::new(stream, MessageFramed).split();
    let reader = async move {
        while let Ok(Some(Ok(message))) =
            tokio::time::timeout(Duration::from_secs(120), source.next()).await
        {
            if in_tx.send(message).await.is_err() {
                break;
            }
        }
    };
    let writer = async move {
        while let Some(message) = out_rx.recv().await {
            if !matches!(
                tokio::time::timeout(Duration::from_secs(5), sink.send(message)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    };
    // A deallocation or TCP half-close can end the session while its last
    // success response is queued. Retain the writer until this queue drains.
    let run = session.run();
    tokio::pin!(run, writer);
    tokio::select! {
        _=reader=>{
            let _ = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, writer) }).await;
        }
        _=&mut writer=>{}
        _=&mut run=>{
            let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
        }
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
