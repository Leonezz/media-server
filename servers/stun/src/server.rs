//! Thin single-loop Tokio driver for standalone RFC 8489 STUN Server (UDP & TCP)
//! backed by Sans-I/O [`StunServerEngine`], [`SharedAuthMiddleware`], and [`StunServerObs`].

use std::{net::SocketAddr, sync::Arc};

use futures::{SinkExt, StreamExt};
use observability::ObservabilityHub;
use server_utils::auth::{
    AuthAction, AuthCredential, AuthProtocol, AuthRequest, SharedAuthMiddleware,
    noop_auth_middleware,
};
use stun_formats::message::{Message, MessageFramed};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_util::codec::Framed;
use utils::net::protocol::Protocol;

use crate::{
    engine::{StunDatagramAction, StunDiscardReason, StunIntegrityParams, StunServerEngine},
    errors::STUNSessionResult,
    obs::StunServerObs,
};

pub struct STUNServer {
    protocol: Protocol,
    address: SocketAddr,
    engine: StunServerEngine,
    auth: SharedAuthMiddleware,
    obs_hub: ObservabilityHub,
}

impl STUNServer {
    pub fn new(protocol: Protocol, address: SocketAddr) -> Self {
        Self {
            protocol,
            address,
            engine: StunServerEngine::default(),
            auth: noop_auth_middleware(),
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_require_fingerprint(mut self, require: bool) -> Self {
        self.engine.require_fingerprint = require;
        self
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(self) -> STUNSessionResult<()> {
        match self.protocol {
            Protocol::Udp => self.run_udp().await,
            Protocol::Tcp => self.run_tcp().await,
        }
    }

    async fn run_udp(self) -> STUNSessionResult<()> {
        let socket = UdpSocket::bind(self.address).await?;
        let local_addr = socket.local_addr()?;
        tracing::info!("STUN server listening on udp://{}", local_addr);

        let (obs, guard) = StunServerObs::register(&self.obs_hub, local_addr, "udp");
        let mut buf = vec![0u8; 4096];

        let res = loop {
            match socket.recv_from(&mut buf).await {
                Ok((n, src_addr)) => {
                    obs.on_rx_bytes(n);
                    let action =
                        process_stun_packet(&buf[..n], src_addr, &self.engine, &self.auth).await;
                    match action {
                        StunDatagramAction::Reply { bytes, error } => {
                            let tx_len = bytes.len();
                            if let Err(err) = socket.send_to(&bytes, src_addr).await {
                                tracing::warn!(
                                    src = %src_addr,
                                    "STUN UDP send_to failed: {}",
                                    err
                                );
                            } else {
                                obs.on_reply(tx_len, error);
                            }
                        }
                        StunDatagramAction::Discard(reason) => {
                            obs.on_discard(reason);
                        }
                    }
                }
                Err(err) => break Err(err.into()),
            }
        };

        guard.close("stopped");
        res
    }

    async fn run_tcp(self) -> STUNSessionResult<()> {
        let listener = TcpListener::bind(self.address).await?;
        let local_addr = listener.local_addr()?;
        tracing::info!("STUN server listening on tcp://{}", local_addr);

        let (obs, guard) = StunServerObs::register(&self.obs_hub, local_addr, "tcp");
        let engine = Arc::new(self.engine);
        let auth = self.auth;

        let res = loop {
            match listener.accept().await {
                Ok((stream, peer_addr)) => {
                    let _ = stream.set_nodelay(true);
                    let engine = Arc::clone(&engine);
                    let auth = Arc::clone(&auth);
                    let obs = obs.clone();
                    tokio::spawn(async move {
                        if let Err(err) =
                            handle_tcp_client(stream, peer_addr, &engine, &auth, &obs).await
                        {
                            tracing::debug!(peer = %peer_addr, "STUN TCP client closed: {}", err);
                        }
                    });
                }
                Err(err) => break Err(err.into()),
            }
        };

        guard.close("stopped");
        res
    }
}

pub(crate) async fn process_stun_packet(
    raw: &[u8],
    peer_addr: SocketAddr,
    engine: &StunServerEngine,
    auth: &SharedAuthMiddleware,
) -> StunDatagramAction {
    let (msg, cred) =
        match StunServerEngine::decode_request_credential(raw, engine.require_fingerprint) {
            Ok(pair) => pair,
            Err(reason) => return StunDatagramAction::Discard(reason),
        };

    let req_username = match &cred {
        AuthCredential::Stun { username, .. } => username.clone(),
        _ => None,
    };

    let auth_req = AuthRequest::new(AuthProtocol::Stun, AuthAction::Bind)
        .with_peer_addr(Some(peer_addr))
        .with_credential(cred);

    match auth.authenticate_stun(&auth_req).await {
        Ok(secret) => {
            let integrity = StunIntegrityParams::from_secret(req_username, secret);
            engine.handle_binding_with_integrity(raw, peer_addr, &integrity)
        }
        Err(decision) => {
            let (kind, bytes) = StunServerEngine::build_auth_rejection(
                msg.message_method(),
                *msg.transaction_id(),
                &decision,
            );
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
    auth: &SharedAuthMiddleware,
    obs: &StunServerObs,
) -> STUNSessionResult<()> {
    let mut framed = Framed::new(stream, MessageFramed);
    while let Some(frame) = framed.next().await {
        let msg = match frame {
            Ok(m) => m,
            Err(_) => {
                obs.on_discard(StunDiscardReason::Malformed);
                break;
            }
        };
        let raw = msg.encode()?;
        obs.on_rx_bytes(raw.len());
        match process_stun_packet(&raw, peer_addr, engine, auth).await {
            StunDatagramAction::Reply { bytes, error } => {
                let tx_len = bytes.len();
                let resp_msg = Message::decode(&bytes)?;
                framed.send(resp_msg).await?;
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
        AuthDecision, AuthFuture, AuthMiddleware, StunAuthFuture, StunSecret,
    };
    use stun_formats::{
        attributes::rfc8489::{ErrorCode, Nonce, Realm, Username, XorMappedAddress},
        builder::MessageBuilder,
        error_codes::{ERROR_CODE_FORBIDDEN, ERROR_CODE_UNAUTHENTICATED},
        header::TransactionId,
    };

    #[derive(Debug)]
    struct TestStunAuth;

    impl AuthMiddleware for TestStunAuth {
        fn authenticate<'a>(&'a self, _request: &'a AuthRequest) -> AuthFuture<'a> {
            Box::pin(async { AuthDecision::unauthorized("stun credentials required") })
        }

        fn authenticate_stun<'a>(&'a self, request: &'a AuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    AuthCredential::Stun {
                        username: Some(u), ..
                    } if u == "banned" => Err(AuthDecision::forbidden("blocked user")),
                    AuthCredential::Stun {
                        username: Some(u), ..
                    } if u == "alice" => Ok(Some(StunSecret::long_term_from_password(
                        "alice",
                        "yams.local",
                        "nonce-1",
                        "s3cr3t",
                    ))),
                    _ => Err(AuthDecision::stun_challenge(
                        "missing credentials",
                        "yams.local",
                        "nonce-1",
                    )),
                }
            })
        }
    }

    #[tokio::test]
    async fn test_stun_auth_middleware_challenge_success_and_forbidden() {
        let engine = StunServerEngine::default();
        let auth: SharedAuthMiddleware = Arc::new(TestStunAuth);
        let peer: SocketAddr = "198.51.100.42:50000".parse().unwrap();

        // 1. Unauthenticated Binding request -> 401 with REALM + NONCE challenge
        let unauth_req = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .with_fingerprint()
            .build()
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
        let banned_req = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username("banned".into()))
            .unwrap()
            .with_fingerprint()
            .build()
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
        let ok_req = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username("alice".into()))
            .unwrap()
            .attr(&Realm("yams.local".into()))
            .unwrap()
            .attr(&Nonce("nonce-1".into()))
            .unwrap()
            .with_long_term_integrity("alice", "yams.local", "s3cr3t")
            .with_fingerprint()
            .build()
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
