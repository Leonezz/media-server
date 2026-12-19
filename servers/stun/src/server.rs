//! Thin single-loop Tokio driver for standalone RFC 8489 STUN Server (UDP & TCP)
//! backed by Sans-I/O [`StunServerEngine`], [`SharedStunProvider`], and [`StunServerObs`].

use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

use futures::{SinkExt, StreamExt};
use observability::ObservabilityHub;
use server_utils::auth::{
    AuthProtocol, RequestMeta, SharedStunProvider, StunAction, StunAuthRequest,
};
use stun_formats::message::{Message, MessageFramed};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_util::codec::Framed;
use utils::net::protocol::Protocol;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, log_task_exit};

use crate::{
    engine::{StunDatagramAction, StunDiscardReason, StunServerEngine},
    errors::{STUNSessionError, STUNSessionResult},
    obs::StunServerObs,
};

pub struct STUNServer {
    protocol: Protocol,
    address: SocketAddr,
    engine: StunServerEngine,
    auth: SharedStunProvider,
    obs_hub: ObservabilityHub,
}

impl STUNServer {
    pub fn new(protocol: Protocol, address: SocketAddr, auth: SharedStunProvider) -> Self {
        Self {
            protocol,
            address,
            engine: StunServerEngine::default(),
            auth,
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_require_fingerprint(mut self, require: bool) -> Self {
        self.engine.require_fingerprint = require;
        self
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn bind(self) -> STUNSessionResult<BoundStunServer> {
        let listener = match self.protocol {
            Protocol::Udp => Listener::Udp(UdpSocket::bind(self.address).await?),
            Protocol::Tcp => Listener::Tcp(TcpListener::bind(self.address).await?),
        };
        Ok(BoundStunServer {
            listener,
            config: self,
        })
    }

    async fn run_udp(self, socket: UdpSocket, stop: CancellationToken) -> STUNSessionResult<()> {
        use std::collections::HashMap;
        let (obs, guard) = StunServerObs::register(&self.obs_hub, socket.local_addr()?, "udp");
        let mut tasks = tokio::task::JoinSet::new();
        let mut peers = HashMap::new();
        let mut send_failures = FailureCount::default();
        let engine = Arc::new(self.engine);
        // One extra byte distinguishes a truncated datagram from a complete request.
        let mut buf = [0u8; 4097];
        let result = loop {
            tokio::select! {
                biased;
                _=stop.cancelled()=>break Ok(()),
                Some(result)=tasks.join_next_with_id()=> {
                    match result {
                        Ok((id,(peer,action)))=>{
                            peers.remove(&id);
                            match action {
                                StunDatagramAction::Reply{bytes,error}=>{
                                    match socket.send_to(&bytes, peer).await {
                                        Ok(n) => obs.on_reply(n, error),
                                        Err(cause) => if let Some(count) = send_failures.record() {
                                            log_failure!(WARN, "stun.udp.reply", &cause,
                                                cause.diagnostic_or("io.failure"),
                                                "STUN reply dropped", count = count, bytes = bytes.len());
                                        },
                                    }
                                }
                                StunDatagramAction::Discard(reason)=>obs.on_discard(reason)
                            }
                        }
                        Err(error) => {
                            peers.remove(&error.id());
                            log_task_exit!("stun.request", &error);
                        }
                    }
                }
                recv=socket.recv_from(&mut buf)=>{
                    let (n,peer)=match recv{Ok(v)=>v,Err(e)=>break Err(e.into())};
                    obs.on_rx_bytes(n);
                    if n==buf.len(){obs.on_discard(StunDiscardReason::Malformed);continue;}
                    if tasks.len()>=128 || peers.values().filter(|ip|**ip==peer.ip()).count()>=8 {
                        observability::counter!("yams_stun_overload_total").increment(1);
                        continue;
                    }
                    let bytes=buf[..n].to_owned();
                    let engine=engine.clone();
                    let auth=self.auth.clone();
                    let handle=tasks.spawn(async move{
                        (peer,process_stun_packet(&bytes,peer,&engine,&auth).await)
                    });
                    peers.insert(handle.id(),peer.ip());
                }
            }
        };
        tasks.abort_all();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                log_task_exit!("stun.request", &error);
            }
        }
        guard.close(if result.is_ok() { "stopped" } else { "failed" });
        result
    }

    async fn run_tcp(
        self,
        listener: TcpListener,
        stop: CancellationToken,
    ) -> STUNSessionResult<()> {
        let (obs, guard) = StunServerObs::register(&self.obs_hub, listener.local_addr()?, "tcp");
        let engine = Arc::new(self.engine);
        let capacity = Arc::new(tokio::sync::Semaphore::new(128));
        let result = server_utils::tcp::serve_tcp(listener, stop, move |stream, peer, shutdown| {
            let permit = capacity.clone().try_acquire_owned();
            let (engine, auth, obs) = (engine.clone(), self.auth.clone(), obs.clone());
            async move {
                let Ok(_permit) = permit else { return };
                tokio::select! {
                    _=shutdown.cancelled()=>{},
                    result = handle_tcp_client(stream, peer, &engine, &auth, &obs) => {
                        if let Err(error) = result {
                            log_failure!(DEBUG, "stun.tcp.session", &error,
                                error.diagnostic_or("stun.session"),
                                "STUN connection closed", ipv6 = peer.is_ipv6());
                        }
                    }
                }
            }
        })
        .await;
        guard.close(if result.is_ok() { "stopped" } else { "failed" });
        Ok(result?)
    }
}

enum Listener {
    Udp(UdpSocket),
    Tcp(TcpListener),
}
pub struct BoundStunServer {
    listener: Listener,
    config: STUNServer,
}
impl BoundStunServer {
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        match &self.listener {
            Listener::Udp(s) => s.local_addr(),
            Listener::Tcp(s) => s.local_addr(),
        }
    }
    pub async fn serve(self, stop: CancellationToken) -> STUNSessionResult<()> {
        match self.listener {
            Listener::Udp(s) => self.config.run_udp(s, stop).await,
            Listener::Tcp(s) => self.config.run_tcp(s, stop).await,
        }
    }
}

pub(crate) async fn process_stun_packet(
    raw: &[u8],
    peer_addr: SocketAddr,
    engine: &StunServerEngine,
    auth: &SharedStunProvider,
) -> StunDatagramAction {
    let (msg, cred) =
        match StunServerEngine::decode_request_credential(raw, engine.require_fingerprint) {
            Ok(pair) => pair,
            Err(error) => return StunDatagramAction::Discard(error.discard_reason()),
        };

    let req_username = cred.username.clone();
    let auth_req = StunAuthRequest {
        meta: RequestMeta::new(AuthProtocol::Stun, Some(peer_addr), None),
        action: StunAction::Bind,
        credential: cred,
    };

    match tokio::time::timeout(std::time::Duration::from_secs(3), auth.lookup(&auth_req))
        .await
        .unwrap_or(Err(server_utils::auth::StunAuthError::Unavailable))
    {
        Ok(decision) => {
            let secret = match decision {
                server_utils::auth::StunDecision::OpenBinding => None,
                server_utils::auth::StunDecision::Verify(secret) => Some(secret),
            };
            let integrity = crate::engine::integrity_from_secret(req_username, secret);
            engine.handle_binding_with_integrity(raw, peer_addr, &integrity)
        }
        Err(server_utils::auth::StunAuthError::Unavailable) => {
            observability::counter!("yams_stun_lookup_failed_total").increment(1);
            StunDatagramAction::Discard(StunDiscardReason::Malformed)
        }
        Err(decision) => {
            let Ok((kind, bytes)) = StunServerEngine::build_auth_rejection(&msg, &decision) else {
                return StunDatagramAction::Discard(crate::engine::StunDiscardReason::Malformed);
            };
            StunDatagramAction::Reply {
                bytes,
                error: Some(kind),
            }
        }
    }
}

async fn handle_tcp_client(
    stream: TcpStream,
    peer_addr: SocketAddr,
    engine: &StunServerEngine,
    auth: &SharedStunProvider,
    obs: &StunServerObs,
) -> STUNSessionResult<()> {
    const READ_TIMEOUT: Duration = Duration::from_secs(15);
    const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
    let mut framed = Framed::new(stream, MessageFramed);
    while let Some(frame) = tokio::time::timeout(READ_TIMEOUT, framed.next())
        .await
        .ctx(STUNSessionError::Timeout, |_| {
            frame!("stun.tcp.receive", timeout_s = READ_TIMEOUT.as_secs())
        })?
    {
        let msg = match frame {
            Ok(m) => m,
            Err(error) => {
                if !matches!(error, stun_formats::errors::StunMessageError::IoError(_)) {
                    obs.on_discard(StunDiscardReason::Malformed);
                }
                return Err(error).ctx(STUNSessionError::MessageError, |e| {
                    frame!("stun.tcp.receive").with_reason(e.diagnostic())
                });
            }
        };
        let raw = msg.encode()?;
        obs.on_rx_bytes(raw.len());
        match process_stun_packet(&raw, peer_addr, engine, auth).await {
            StunDatagramAction::Reply { bytes, error } => {
                let tx_len = bytes.len();
                let resp_msg = Message::decode(&bytes)?;
                tokio::time::timeout(WRITE_TIMEOUT, framed.send(resp_msg))
                    .await
                    .ctx(STUNSessionError::Timeout, |_| {
                        frame!("stun.tcp.reply", timeout_s = WRITE_TIMEOUT.as_secs())
                    })?
                    .ctx(STUNSessionError::MessageError, |e| {
                        frame!("stun.tcp.reply", bytes = tx_len).with_reason(e.diagnostic())
                    })?;
                obs.on_reply(tx_len, error);
            }
            StunDatagramAction::Discard(reason) => {
                obs.on_discard(reason);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use server_utils::auth::{
        StunAuthError, StunAuthFuture, StunCredential, StunCredentialProvider, StunSecret,
    };
    use stun_formats::{
        attributes::rfc8489::{ErrorCode, Nonce, Realm, Username, XorMappedAddress},
        builder::Signing,
        error_codes::{ERROR_CODE_FORBIDDEN, ERROR_CODE_UNAUTHENTICATED},
        header::TransactionId,
        methods::StunMethod,
    };

    #[derive(Debug)]
    struct UnexpectedLookup;

    impl StunCredentialProvider for UnexpectedLookup {
        fn lookup<'a>(&'a self, _: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            panic!("invalid STUN credential reached the provider");
        }
    }

    #[tokio::test]
    async fn malformed_credentials_are_silent_and_never_anonymous() {
        use crate::errors::StunRequestError;
        use stun_formats::errors::StunMessageError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let auth: SharedStunProvider = Arc::new(UnexpectedLookup);
        let peer = "127.0.0.1:50000".parse().unwrap();
        let engine = StunServerEngine::default();
        let marker = "PRIVATE_CREDENTIAL";
        let request = || Message::request(StunMethod::BINDING, TransactionId::new_random());
        for (field, attribute) in [
            ("username", request().attr(&Username(marker.into()))),
            ("realm", request().attr(&Realm(marker.into()))),
            ("nonce", request().attr(&Nonce(marker.into()))),
        ] {
            let mut raw = attribute
                .unwrap()
                .finish(Signing::default())
                .unwrap()
                .encode()
                .unwrap();
            let start = raw
                .windows(marker.len())
                .position(|w| w == marker.as_bytes())
                .unwrap();
            raw[start + marker.len() - 1] = 0xff;
            let Err(error) = StunServerEngine::decode_request_credential(&raw, false) else {
                panic!("invalid {field} was accepted");
            };
            assert!(matches!(error, StunRequestError::Credential(_)));
            assert!(matches!(
                find_source::<StunMessageError>(&error),
                Some(StunMessageError::InvalidUtf8(source))
                    if source.utf8_error().valid_up_to() == marker.len() - 1
            ));
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "stun.invalid_utf8");
            let text = format!("{error} {error:#?} {report}");
            assert!(text.contains(&format!("field={field}")));
            assert!(!text.contains("PRIVATE_"));
            assert!(!text.contains("80, 82, 73, 86"));
            assert!(matches!(
                process_stun_packet(&raw, peer, &engine, &auth).await,
                StunDatagramAction::Discard(StunDiscardReason::Malformed)
            ));
        }
    }

    #[derive(Debug)]
    struct SlowLookup(tokio::sync::Notify);

    impl StunCredentialProvider for SlowLookup {
        fn lookup<'a>(&'a self, req: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                if req.credential.username.as_deref() == Some("slow") {
                    self.0.notify_one();
                    return std::future::pending().await;
                }
                Ok(server_utils::auth::StunDecision::OpenBinding)
            })
        }
    }

    #[tokio::test]
    async fn pending_stun_lookup_never_blocks_other_clients_or_socket_shutdown() {
        let provider = Arc::new(SlowLookup(tokio::sync::Notify::new()));
        let bound = STUNServer::new(
            Protocol::Udp,
            "127.0.0.1:0".parse().unwrap(),
            provider.clone(),
        )
        .bind()
        .await
        .unwrap();
        let addr = bound.local_addr().unwrap();
        let stop = CancellationToken::new();
        let service = tokio::spawn(bound.serve(stop.clone()));
        let slow = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fast = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let slow_request = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .attr(&Username("slow".into()))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        let fast_request = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        slow.send_to(&slow_request, addr).await.unwrap();
        let deadline = Duration::from_secs(1);
        tokio::time::timeout(deadline, provider.0.notified())
            .await
            .unwrap();
        fast.send_to(&fast_request, addr).await.unwrap();
        let mut response = [0; 256];
        let (n, _) = tokio::time::timeout(deadline, fast.recv_from(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(
            Message::decode(&response[..n])
                .unwrap()
                .has_attr::<XorMappedAddress>()
        );
        stop.cancel();
        tokio::time::timeout(deadline, service)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        UdpSocket::bind(addr).await.unwrap();
    }

    #[derive(Debug)]
    struct TestStunAuth;

    impl StunCredentialProvider for TestStunAuth {
        fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    StunCredential {
                        username: Some(u), ..
                    } if u == "banned" => Err(StunAuthError::Forbidden),
                    StunCredential {
                        username: Some(u), ..
                    } if u == "alice" => Ok(server_utils::auth::StunDecision::Verify(
                        StunSecret::long_term_from_password(
                            "alice",
                            "yams.local",
                            "nonce-1",
                            "s3cr3t",
                        ),
                    )),
                    _ => Err(StunAuthError::challenge("yams.local", "nonce-1")),
                }
            })
        }
    }

    #[tokio::test]
    async fn test_stun_auth_middleware_challenge_success_and_forbidden() {
        let engine = StunServerEngine::default();
        let auth: SharedStunProvider = Arc::new(TestStunAuth);
        let peer: SocketAddr = "198.51.100.42:50000".parse().unwrap();

        // 1. Unauthenticated Binding request -> 401 with REALM + NONCE challenge
        let unauth_req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        let StunDatagramAction::Reply { bytes, error } =
            process_stun_packet(&unauth_req, peer, &engine, &auth).await
        else {
            panic!("expected 401 reply");
        };
        assert!(error.is_some());
        let resp_401 = Message::decode(&bytes).unwrap();
        assert_eq!(
            resp_401.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ERROR_CODE_UNAUTHENTICATED
        );
        assert_eq!(
            resp_401.get_attr::<Realm>().unwrap().unwrap().0,
            "yams.local"
        );
        assert_eq!(resp_401.get_attr::<Nonce>().unwrap().unwrap().0, "nonce-1");

        // 2. Banned user -> 403 Forbidden
        let banned_req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .attr(&Username("banned".into()))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap()
            .encode()
            .unwrap();
        let StunDatagramAction::Reply { bytes, .. } =
            process_stun_packet(&banned_req, peer, &engine, &auth).await
        else {
            panic!("expected 403 reply");
        };
        let resp_403 = Message::decode(&bytes).unwrap();
        assert_eq!(
            resp_403.get_attr::<ErrorCode>().unwrap().unwrap().code,
            ERROR_CODE_FORBIDDEN
        );

        // 3. Valid long-term credential -> signed 200 Success + XOR-MAPPED-ADDRESS
        let ok_req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .attr(&Username("alice".into()))
            .unwrap()
            .attr(&Realm("yams.local".into()))
            .unwrap()
            .attr(&Nonce("nonce-1".into()))
            .unwrap()
            .finish(Signing::fingerprint().with_long_term_integrity(
                "alice",
                "yams.local",
                "s3cr3t",
            ))
            .unwrap()
            .encode()
            .unwrap();
        let StunDatagramAction::Reply { bytes, error } =
            process_stun_packet(&ok_req, peer, &engine, &auth).await
        else {
            panic!("expected 200 reply");
        };
        assert!(error.is_none());
        let resp_200 = Message::decode(&bytes).unwrap();
        assert_eq!(
            resp_200.get_attr::<XorMappedAddress>().unwrap().unwrap().0,
            peer
        );
    }
}
