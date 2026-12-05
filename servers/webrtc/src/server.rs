//! Single-UDP-port `WebRtcServer` with two-level routing (`ufrag` + `SocketAddr`)
//! and typed `ServiceBus` handlers for WHIP / WHEP / DELETE.

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use observability::ObservabilityHub;
use server_utils::{
    contracts::webrtc::{
        WebRtcDeleteSessionRequest, WebRtcDeleteSessionResponse, WhepPlayRequest, WhepPlayResponse,
        WhipPublishRequest, WhipPublishResponse,
    },
    service_bus::{ServiceBus, ServiceReceiver},
};
use stream_center::{
    events::{EndpointInfo, StreamCenterEvent},
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
};
use uuid::Uuid;

use crate::{
    cert::ServerCertificate,
    config::WebRtcServerConfig,
    demux::{DemuxKind, demux_packet},
    errors::{WebRtcServerError, WebRtcServerResult},
    ice::{IceLiteAgent, extract_local_ufrag},
    negotiate::{NegotiateParams, SessionRole, negotiate_sdp},
    obs::WebRtcSessionNode,
    session::{IncomingUdpPacket, SessionCommand, SessionNotify, StreamHandle, WebRtcSession},
};

#[derive(Clone)]
struct SessionEntry {
    session_id: String,
    cmd_tx: mpsc::Sender<SessionCommand>,
}

pub struct WebRtcServer {
    config: WebRtcServerConfig,
    cert: ServerCertificate,
    stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
    service_bus: ServiceBus,
    obs_hub: ObservabilityHub,
    ufrag_routes: HashMap<String, SessionEntry>,
    addr_routes: HashMap<SocketAddr, SessionEntry>,
    sessions: HashMap<String, SessionEntry>,
}

impl WebRtcServer {
    pub fn new(
        config: WebRtcServerConfig,
        stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
        service_bus: ServiceBus,
    ) -> WebRtcServerResult<Self> {
        let cert = ServerCertificate::generate()?;
        tracing::info!(
            "WebRtcServer initialized, DTLS SHA-256 fingerprint: {}",
            cert.sha256_fingerprint
        );
        Ok(Self {
            config,
            cert,
            stream_center_tx,
            service_bus,
            obs_hub: ObservabilityHub::noop(),
            ufrag_routes: HashMap::new(),
            addr_routes: HashMap::new(),
            sessions: HashMap::new(),
        })
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(mut self) -> WebRtcServerResult<()> {
        let bind_addr = format!("{}:{}", self.config.address, self.config.port);
        let socket = Arc::new(UdpSocket::bind(&bind_addr).await?);
        let actual_port = socket.local_addr()?.port();
        tracing::info!(
            "WebRtcServer listening on udp://{}, candidate_ips={:?}",
            socket.local_addr()?,
            self.config.candidate_ips
        );

        let mut whip_rx: ServiceReceiver<WhipPublishRequest> = self.service_bus.register().await?;
        let mut whep_rx: ServiceReceiver<WhepPlayRequest> = self.service_bus.register().await?;
        let mut del_rx: ServiceReceiver<WebRtcDeleteSessionRequest> =
            self.service_bus.register().await?;

        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<SessionNotify>();
        let mut recv_buf = vec![0u8; 65536];

        loop {
            tokio::select! {
                recv = socket.recv_from(&mut recv_buf) => {
                    match recv {
                        Ok((n, src_addr)) => {
                            self.dispatch_udp(&recv_buf[..n], src_addr);
                        }
                        Err(err) => {
                            tracing::warn!("WebRtcServer UDP recv_from error: {}", err);
                        }
                    }
                }
                Some(call) = whip_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    let resp = self
                        .handle_whip_publish(req, actual_port, socket.clone(), notify_tx.clone())
                        .await
                        .map_err(|e| e.to_string());
                    let _ = responder.send(resp);
                }
                Some(call) = whep_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    let resp = self
                        .handle_whep_play(req, actual_port, socket.clone(), notify_tx.clone())
                        .await
                        .map_err(|e| e.to_string());
                    let _ = responder.send(resp);
                }
                Some(call) = del_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    let deleted = self.handle_delete_session(&req.session_id).await;
                    let _ = responder.send(WebRtcDeleteSessionResponse { deleted });
                }
                Some(notify) = notify_rx.recv() => {
                    self.handle_session_notify(notify);
                }
            }
        }
    }

    fn dispatch_udp(&self, data: &[u8], src_addr: SocketAddr) {
        if let Some(entry) = self.addr_routes.get(&src_addr) {
            let _ = entry
                .cmd_tx
                .try_send(SessionCommand::Packet(IncomingUdpPacket {
                    src_addr,
                    data: data.to_vec(),
                }));
            return;
        }

        let kind = demux_packet(data);
        if kind == DemuxKind::Stun {
            match extract_local_ufrag(data) {
                Some(ufrag) => {
                    if let Some(entry) = self.ufrag_routes.get(&ufrag) {
                        let _ = entry
                            .cmd_tx
                            .try_send(SessionCommand::Packet(IncomingUdpPacket {
                                src_addr,
                                data: data.to_vec(),
                            }));
                    } else {
                        observability::obs_event!(
                            warn,
                            domain = "webrtc",
                            kind = "ice.unknown_ufrag",
                            src = %src_addr,
                            ufrag = %ufrag,
                        );
                        tracing::warn!(
                            src = %src_addr,
                            ufrag = %ufrag,
                            "WebRtcServer STUN packet for unknown ufrag"
                        );
                    }
                }
                None => {
                    observability::obs_event!(
                        warn,
                        domain = "webrtc",
                        kind = "ice.missing_ufrag",
                        src = %src_addr,
                    );
                    tracing::warn!(
                        src = %src_addr,
                        len = data.len(),
                        "WebRtcServer failed to extract ufrag from STUN packet"
                    );
                }
            }
        } else {
            observability::obs_event!(
                warn,
                domain = "webrtc",
                kind = "udp.unbound_non_stun",
                src = %src_addr,
                packet_kind = ?kind,
            );
            tracing::warn!(
                src = %src_addr,
                kind = ?kind,
                len = data.len(),
                "WebRtcServer received non-STUN packet from unbound addr"
            );
        }
    }

    async fn handle_whip_publish(
        &mut self,
        req: WhipPublishRequest,
        udp_port: u16,
        socket: Arc<UdpSocket>,
        notify_tx: mpsc::UnboundedSender<SessionNotify>,
    ) -> WebRtcServerResult<WhipPublishResponse> {
        let stream_id = StreamIdentifier {
            app: req.app,
            stream_name: req.stream_name,
        };
        let stream_key = stream_id.to_string();

        let mut ice = IceLiteAgent::new(String::new(), String::new());
        let negotiated = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &req.offer_sdp,
            local_ufrag: &ice.local_ufrag,
            local_pwd: &ice.local_pwd,
            cert_fingerprint: &self.cert.sha256_fingerprint,
            candidate_ips: &self.config.candidate_ips,
            udp_port,
            has_video: true,
            has_audio: true,
        })?;
        ice.remote_ufrag = negotiated.remote_ufrag.clone();
        ice.remote_pwd = negotiated.remote_pwd.clone();

        let session_id = Uuid::new_v4().to_string();

        let (res_tx, res_rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::Publish {
                protocol: PublishProtocol::WebRTC,
                stream_id: stream_id.clone(),
                endpoint: EndpointInfo::new(Some(session_id.clone()), None),
                context: req.query_params,
                result_sender: res_tx,
            })
            .map_err(|_| WebRtcServerError::Ice("stream center channel closed".into()))?;
        let pub_resp = res_rx.await.map_err(|_| {
            WebRtcServerError::Ice("stream center publish response dropped".into())
        })??;

        let etag = ice.local_ufrag.clone();
        let answer_sdp = negotiated.answer_sdp.clone();
        let local_ufrag = ice.local_ufrag.clone();
        let candidate_ips = self
            .config
            .candidate_ips
            .iter()
            .map(|ip| format!("{ip}:{udp_port}"))
            .collect();

        let mut labels = BTreeMap::new();
        labels.insert("role".to_owned(), "whip_publish".to_owned());
        labels.insert("stream".to_owned(), stream_key.clone());
        let obs_guard = self.obs_hub.register(
            &session_id,
            labels,
            WebRtcSessionNode::new(stream_key, local_ufrag.clone(), &negotiated, candidate_ips),
        );

        let (cmd_tx, cmd_rx) = mpsc::channel(512);
        let session = WebRtcSession::new(
            session_id.clone(),
            stream_id,
            ice,
            self.cert.dtls_cert.clone(),
            negotiated,
            socket,
            self.stream_center_tx.clone(),
            notify_tx,
            cmd_rx,
            StreamHandle::Publish(pub_resp),
            Duration::from_millis(self.config.ice_timeout_ms),
            obs_guard,
        )?;

        let entry = SessionEntry {
            session_id: session_id.clone(),
            cmd_tx,
        };
        self.ufrag_routes.insert(local_ufrag, entry.clone());
        self.sessions.insert(session_id.clone(), entry);

        tokio::spawn(session.run());

        Ok(WhipPublishResponse {
            session_id,
            answer_sdp,
            etag,
        })
    }

    async fn handle_whep_play(
        &mut self,
        req: WhepPlayRequest,
        udp_port: u16,
        socket: Arc<UdpSocket>,
        notify_tx: mpsc::UnboundedSender<SessionNotify>,
    ) -> WebRtcServerResult<WhepPlayResponse> {
        let stream_id = StreamIdentifier {
            app: req.app,
            stream_name: req.stream_name,
        };
        let stream_key = stream_id.to_string();

        let (desc_tx, desc_rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::Describe {
                stream_id: stream_id.clone(),
                result_sender: desc_tx,
            })
            .map_err(|_| WebRtcServerError::Ice("stream center channel closed".into()))?;
        let desc = desc_rx
            .await
            .map_err(|_| WebRtcServerError::Ice("stream center describe dropped".into()))??;

        let session_id = Uuid::new_v4().to_string();

        let (sub_tx, sub_rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::Subscribe {
                stream_id: stream_id.clone(),
                protocol: PlayProtocol::WebRTC,
                endpoint: EndpointInfo::new(Some(session_id.clone()), None),
                context: req.query_params,
                result_sender: sub_tx,
            })
            .map_err(|_| WebRtcServerError::Ice("stream center channel closed".into()))?;
        let sub_resp = sub_rx
            .await
            .map_err(|_| WebRtcServerError::Ice("stream center subscribe dropped".into()))??;

        let mut ice = IceLiteAgent::new(String::new(), String::new());
        let (has_video, has_audio) = if !desc.has_video && !desc.has_audio {
            (true, true)
        } else {
            (desc.has_video, desc.has_audio)
        };
        let negotiated = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhepPlay,
            offer_sdp: &req.offer_sdp,
            local_ufrag: &ice.local_ufrag,
            local_pwd: &ice.local_pwd,
            cert_fingerprint: &self.cert.sha256_fingerprint,
            candidate_ips: &self.config.candidate_ips,
            udp_port,
            has_video,
            has_audio,
        })?;
        ice.remote_ufrag = negotiated.remote_ufrag.clone();
        ice.remote_pwd = negotiated.remote_pwd.clone();

        let etag = ice.local_ufrag.clone();
        let answer_sdp = negotiated.answer_sdp.clone();
        let local_ufrag = ice.local_ufrag.clone();
        let candidate_ips = self
            .config
            .candidate_ips
            .iter()
            .map(|ip| format!("{ip}:{udp_port}"))
            .collect();

        let mut labels = BTreeMap::new();
        labels.insert("role".to_owned(), "whep_play".to_owned());
        labels.insert("stream".to_owned(), stream_key.clone());
        let obs_guard = self.obs_hub.register(
            &session_id,
            labels,
            WebRtcSessionNode::new(stream_key, local_ufrag.clone(), &negotiated, candidate_ips),
        );

        let (cmd_tx, cmd_rx) = mpsc::channel(512);
        let session = WebRtcSession::new(
            session_id.clone(),
            stream_id,
            ice,
            self.cert.dtls_cert.clone(),
            negotiated,
            socket,
            self.stream_center_tx.clone(),
            notify_tx,
            cmd_rx,
            StreamHandle::Subscribe(sub_resp),
            Duration::from_millis(self.config.ice_timeout_ms),
            obs_guard,
        )?;

        let entry = SessionEntry {
            session_id: session_id.clone(),
            cmd_tx,
        };
        self.ufrag_routes.insert(local_ufrag, entry.clone());
        self.sessions.insert(session_id.clone(), entry);

        tokio::spawn(session.run());

        Ok(WhepPlayResponse {
            session_id,
            answer_sdp,
            etag,
        })
    }

    async fn handle_delete_session(&mut self, session_id: &str) -> bool {
        if let Some(entry) = self.sessions.remove(session_id) {
            let _ = entry.cmd_tx.send(SessionCommand::Close).await;
            true
        } else {
            false
        }
    }

    fn handle_session_notify(&mut self, notify: SessionNotify) {
        match notify {
            SessionNotify::PeerAddrBound {
                session_id,
                peer_addr,
            } => {
                self.addr_routes.retain(|_, v| v.session_id != session_id);
                if let Some(entry) = self.sessions.get(&session_id).cloned() {
                    self.addr_routes.insert(peer_addr, entry);
                }
            }
            SessionNotify::Closed {
                session_id,
                local_ufrag,
                peer_addr,
            } => {
                self.sessions.remove(&session_id);
                self.ufrag_routes.remove(&local_ufrag);
                if let Some(addr) = peer_addr {
                    self.addr_routes.remove(&addr);
                } else {
                    self.addr_routes.retain(|_, v| v.session_id != session_id);
                }
            }
        }
    }
}
