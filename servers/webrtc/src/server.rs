//! Dual-Stack UDP + RFC 6544/4571 `ICE-TCP` `WebRtcServer` with 3-level routing
//! (`SocketAddr` / `TcpConnId`, `ufrag`, and `TransactionId` `session_tag`) and typed
//! `ServiceBus` handlers for WHIP, WHEP (client-offer & server-offer), PATCH (Trickle ICE,
//! ICE Restart, WHEP Answer), and DELETE.

use std::{
    collections::HashMap,
    future::pending,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use futures::{SinkExt, StreamExt};
use observability::ObservabilityHub;
use rand::Rng;
use server_utils::{
    contracts::webrtc::{
        IceMode, WebRtcDeleteSessionRequest, WebRtcDeleteSessionResponse,
        WebRtcPatchSessionRequest, WebRtcSelectLayerRequest, WebRtcSelectLayerResponse,
        WebRtcSignalingError, WhepPlayRequest, WhepPlayResponse, WhipPublishRequest,
        WhipPublishResponse,
    },
    service_bus::{ServiceBus, ServiceReceiver},
};
use stream_center::{
    errors::StreamCenterError,
    events::{EndpointInfo, StreamCenterEvent, StreamTrackIds, TrackState},
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use stun_proto::tx_pool::extract_transaction_tag;
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time,
};
use tokio_util::{bytes::Bytes, codec::Framed, sync::CancellationToken};
use uuid::Uuid;
use webrtc_formats::{rfc4571::Rfc4571Framed, sdp_extension::rfc8830::Msid};

use crate::{
    cert::ServerCertificate,
    config::WebRtcServerConfig,
    demux::{DemuxKind, demux_packet},
    errors::{WebRtcServerError, WebRtcServerResult},
    ice::{IceAgent, IceAgentConfig, IceRole, ResolvedIceServer, extract_local_ufrag},
    negotiate::{
        NegotiateParams, SessionRole, WhepMsidConfig, WhepOfferParams, generate_whep_offer,
        negotiate_sdp,
    },
    obs::{WebRtcServerObs, WebRtcSessionObs},
    session::{IncomingPacket, SessionCommand, SessionNotify, StreamHandle, WebRtcSession},
    transport::{
        BoundUdpSockets, TransportId, bind_dual_stack_tcp, bind_dual_stack_udp, resolve_ice_servers,
    },
};

const TCP_FIRST_PACKET_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_OUTBOUND_QUEUE_CAP: usize = 256;

/// WHIP signals the codec before the first decoder config reaches the source.
/// That first header confirms the advertised codec. Later replacements invalidate it.
fn track_matches_offer<C: PartialEq>(offered: TrackState<C>, current: TrackState<C>) -> bool {
    matches!(
        (offered, current),
        (
            TrackState::Present { codec, revision },
            TrackState::Present { codec: actual, revision: latest }
        ) if codec == actual && (revision == latest || (revision == 0 && latest == 1))
    )
}

#[derive(Clone)]
struct SessionEntry {
    session_id: String,
    cmd_tx: mpsc::Sender<SessionCommand>,
}

enum TcpMuxEvent {
    Packet(IncomingPacket),
    Closed(u64),
}

pub struct WebRtcServer {
    config: WebRtcServerConfig,
    resolved_ice_servers: Vec<ResolvedIceServer>,
    cert: ServerCertificate,
    stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
    service_bus: ServiceBus,
    obs_hub: ObservabilityHub,
    ufrag_routes: HashMap<String, SessionEntry>,
    addr_routes: HashMap<SocketAddr, SessionEntry>,
    tag_routes: HashMap<u32, SessionEntry>,
    tcp_routes: HashMap<u64, SessionEntry>,
    sessions: HashMap<String, SessionEntry>,
    next_tcp_conn_id: u64,
    session_tasks: JoinSet<()>,
}

/// Owns the actual bound sockets and signaling registrations until serving starts.
pub struct PreparedWebRtcServer {
    server: WebRtcServer,
    bindings: WebRtcBindings,
}

struct WebRtcBindings {
    udp_sockets: BoundUdpSockets,
    tcp_v4: Option<TcpListener>,
    tcp_v6: Option<TcpListener>,
    tcp_port: Option<u16>,
    active_candidate_ips: Vec<IpAddr>,
    whip_rx: ServiceReceiver<WhipPublishRequest>,
    whep_rx: ServiceReceiver<WhepPlayRequest>,
    patch_rx: ServiceReceiver<WebRtcPatchSessionRequest>,
    layer_rx: ServiceReceiver<WebRtcSelectLayerRequest>,
    del_rx: ServiceReceiver<WebRtcDeleteSessionRequest>,
}

impl PreparedWebRtcServer {
    pub fn bound_port(&self) -> u16 {
        self.bindings.udp_sockets.port
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> WebRtcServerResult<()> {
        self.server.serve_until(self.bindings, shutdown).await
    }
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
            resolved_ice_servers: Vec::new(),
            cert,
            stream_center_tx,
            service_bus,
            obs_hub: ObservabilityHub::noop(),
            ufrag_routes: HashMap::new(),
            addr_routes: HashMap::new(),
            tag_routes: HashMap::new(),
            tcp_routes: HashMap::new(),
            sessions: HashMap::new(),
            next_tcp_conn_id: 1,
            session_tasks: JoinSet::new(),
        })
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(self) -> WebRtcServerResult<()> {
        self.prepare()
            .await?
            .run_until(CancellationToken::new())
            .await
    }

    pub async fn prepare(mut self) -> WebRtcServerResult<PreparedWebRtcServer> {
        // The signaling and UDP dispatch loop must never wait on a per-session DNS lookup.
        self.resolved_ice_servers =
            resolve_ice_servers(self.config.ice_mode, &self.config.ice_servers).await;
        let udp_sockets = bind_dual_stack_udp(&self.config.address, self.config.port)?;
        let udp_port = udp_sockets.port;

        let (tcp_v4, tcp_v6, tcp_port) = if self.config.enable_tcp {
            match bind_dual_stack_tcp(&self.config.address, udp_port)
                .or_else(|_| bind_dual_stack_tcp(&self.config.address, 0))
            {
                Ok((l4, l6, port)) => (l4, l6, port),
                Err(err) => {
                    tracing::warn!("WebRtcServer failed to bind ICE-TCP listener: {}", err);
                    (None, None, None)
                }
            }
        } else {
            (None, None, None)
        };

        let active_candidate_ips: Vec<IpAddr> = self
            .config
            .effective_candidate_ips()
            .iter()
            .copied()
            .filter(|ip| {
                (ip.is_ipv4() && udp_sockets.v4.is_some())
                    || (ip.is_ipv6() && udp_sockets.v6.is_some())
            })
            .collect();

        let bindings = WebRtcBindings {
            udp_sockets,
            tcp_v4,
            tcp_v6,
            tcp_port,
            active_candidate_ips,
            whip_rx: self.service_bus.register().await?,
            whep_rx: self.service_bus.register().await?,
            patch_rx: self.service_bus.register().await?,
            layer_rx: self.service_bus.register().await?,
            del_rx: self.service_bus.register().await?,
        };
        Ok(PreparedWebRtcServer {
            server: self,
            bindings,
        })
    }

    async fn serve_until(
        mut self,
        bindings: WebRtcBindings,
        shutdown: CancellationToken,
    ) -> WebRtcServerResult<()> {
        let WebRtcBindings {
            udp_sockets,
            tcp_v4,
            tcp_v6,
            tcp_port,
            active_candidate_ips,
            mut whip_rx,
            mut whep_rx,
            mut patch_rx,
            mut layer_rx,
            mut del_rx,
        } = bindings;
        let udp_port = udp_sockets.port;
        tracing::info!(udp_port, ?tcp_port, ?active_candidate_ips, "WebRTC ready");
        let mut tcp_tasks = JoinSet::new();
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<SessionNotify>();
        let (tcp_ev_tx, mut tcp_ev_rx) = mpsc::channel::<TcpMuxEvent>(1024);

        let mut recv_buf_v4 = vec![0u8; 65536];
        let mut recv_buf_v6 = if udp_sockets.v6.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(result) = self.session_tasks.join_next() => {
                    if let Err(err) = result {
                        tracing::warn!(%err, "WebRTC session task failed");
                    }
                }
                Some(result) = tcp_tasks.join_next() => {
                    if let Err(err) = result {
                        tracing::warn!(%err, "ICE TCP task failed");
                    }
                }
                recv4 = recv_udp_opt(udp_sockets.v4.as_deref(), &mut recv_buf_v4) => {
                    match recv4 {
                        Ok((n, src_addr)) => {
                            self.dispatch_packet(
                                IncomingPacket {
                                    transport_id: TransportId::UdpV4,
                                    src_addr,
                                    tcp_tx: None,
                                    data: recv_buf_v4[..n].to_vec(),
                                },
                                &mut notify_rx,
                            );
                        }
                        Err(err) => {
                            tracing::warn!("WebRtcServer UDPv4 recv_from error: {}", err);
                        }
                    }
                }
                recv6 = recv_udp_opt(udp_sockets.v6.as_deref(), &mut recv_buf_v6) => {
                    match recv6 {
                        Ok((n, src_addr)) => {
                            self.dispatch_packet(
                                IncomingPacket {
                                    transport_id: TransportId::UdpV6,
                                    src_addr,
                                    tcp_tx: None,
                                    data: recv_buf_v6[..n].to_vec(),
                                },
                                &mut notify_rx,
                            );
                        }
                        Err(err) => {
                            tracing::warn!("WebRtcServer UDPv6 recv_from error: {}", err);
                        }
                    }
                }
                acc4 = accept_tcp_opt(tcp_v4.as_ref()) => {
                    if let Ok((stream, peer_addr)) = acc4 {
                        let conn_id = self.alloc_tcp_conn_id();
                        tcp_tasks.spawn(ice_tcp_connection(conn_id, stream, peer_addr, tcp_ev_tx.clone()));
                    }
                }
                acc6 = accept_tcp_opt(tcp_v6.as_ref()) => {
                    if let Ok((stream, peer_addr)) = acc6 {
                        let conn_id = self.alloc_tcp_conn_id();
                        tcp_tasks.spawn(ice_tcp_connection(conn_id, stream, peer_addr, tcp_ev_tx.clone()));
                    }
                }
                Some(tcp_ev) = tcp_ev_rx.recv() => {
                    match tcp_ev {
                        TcpMuxEvent::Packet(pkt) => self.dispatch_packet(pkt, &mut notify_rx),
                        TcpMuxEvent::Closed(conn_id) => {
                            self.tcp_routes.remove(&conn_id);
                        }
                    }
                }
                Some(call) = whip_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    let resp = self
                        .handle_whip_publish(
                            req,
                            &active_candidate_ips,
                            udp_port,
                            tcp_port,
                            udp_sockets.clone(),
                            notify_tx.clone(),
                        )
                        .await
                        .map_err(map_server_error_to_signaling);
                    if let Err(Ok(orphan)) = responder.send(resp) {
                        self.handle_delete_session(&orphan.session_id).await;
                    }
                }
                Some(call) = whep_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    let resp = self
                        .handle_whep_play(
                            req,
                            &active_candidate_ips,
                            udp_port,
                            tcp_port,
                            udp_sockets.clone(),
                            notify_tx.clone(),
                        )
                        .await
                        .map_err(map_server_error_to_signaling);
                    if let Err(Ok(orphan)) = responder.send(resp) {
                        self.handle_delete_session(&orphan.session_id).await;
                    }
                }
                Some(call) = patch_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    self.handle_patch_session(req, responder);
                }
                Some(call) = layer_rx.recv() => {
                    let (req, responder) = call.into_parts();
                    self.handle_select_layer(req, responder);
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
        // Release signaling first, then close all command senders so session cleanup runs.
        drop((whip_rx, whep_rx, patch_rx, layer_rx, del_rx, tcp_v4, tcp_v6));
        self.sessions.clear();
        self.addr_routes.clear();
        self.tag_routes.clear();
        self.ufrag_routes.clear();
        self.tcp_routes.clear();
        tcp_tasks.shutdown().await;
        while let Some(result) = self.session_tasks.join_next().await {
            if let Err(err) = result {
                tracing::warn!(%err, "WebRTC session shutdown failed");
            }
        }
        Ok(())
    }

    fn alloc_tcp_conn_id(&mut self) -> u64 {
        let id = self.next_tcp_conn_id;
        self.next_tcp_conn_id = self.next_tcp_conn_id.wrapping_add(1).max(1);
        id
    }

    fn alloc_session_tag(&self) -> u32 {
        let mut rng = rand::rng();
        loop {
            let tag: u32 = rng.random();
            if tag != 0 && !self.tag_routes.contains_key(&tag) {
                return tag;
            }
        }
    }

    fn dispatch_packet(
        &mut self,
        pkt: IncomingPacket,
        notify_rx: &mut mpsc::UnboundedReceiver<SessionNotify>,
    ) {
        while let Ok(notify) = notify_rx.try_recv() {
            self.handle_session_notify(notify);
        }

        if let TransportId::Tcp(conn_id) = pkt.transport_id
            && let Some(entry) = self.tcp_routes.get(&conn_id)
        {
            let _ = entry.cmd_tx.try_send(SessionCommand::Packet(pkt));
            return;
        }

        if matches!(pkt.transport_id, TransportId::UdpV4 | TransportId::UdpV6)
            && let Some(entry) = self.addr_routes.get(&pkt.src_addr)
        {
            let _ = entry.cmd_tx.try_send(SessionCommand::Packet(pkt));
            return;
        }

        let kind = demux_packet(&pkt.data);
        if kind == DemuxKind::Stun {
            if let Some(ufrag) = extract_local_ufrag(&pkt.data) {
                if let Some(entry) = self.ufrag_routes.get(&ufrag).cloned() {
                    if let TransportId::Tcp(conn_id) = pkt.transport_id {
                        self.tcp_routes.insert(conn_id, entry.clone());
                    }
                    let _ = entry.cmd_tx.try_send(SessionCommand::Packet(pkt));
                } else {
                    WebRtcServerObs::on_unknown_ufrag(pkt.src_addr, &ufrag);
                    tracing::warn!(
                        src = %pkt.src_addr,
                        ufrag = %ufrag,
                        "WebRtcServer STUN packet for unknown ufrag"
                    );
                }
                return;
            }

            if let Some(tag) = extract_transaction_tag(&pkt.data)
                && let Some(entry) = self.tag_routes.get(&tag)
            {
                let _ = entry.cmd_tx.try_send(SessionCommand::Packet(pkt));
                return;
            }

            WebRtcServerObs::on_missing_ufrag(pkt.src_addr);
            tracing::warn!(
                src = %pkt.src_addr,
                len = pkt.data.len(),
                "WebRtcServer failed to route STUN packet by ufrag or session_tag"
            );
        } else {
            WebRtcServerObs::on_unbound_non_stun(pkt.src_addr, kind);
            tracing::warn!(
                src = %pkt.src_addr,
                kind = ?kind,
                len = pkt.data.len(),
                "WebRtcServer received non-STUN packet from unbound peer"
            );
        }
    }

    fn new_session_ice(
        &self,
        offer: Option<&str>,
        candidate_ips: &[IpAddr],
        udp_port: u16,
        tcp_port: Option<u16>,
    ) -> IceAgent {
        // Full ICE controls when offering or answering an ICE-Lite peer.
        let initial_role =
            if self.config.ice_mode == IceMode::Full && offer.is_none_or(sdp_contains_ice_lite) {
                IceRole::Controlling
            } else {
                IceRole::Controlled
            };
        let consent_timeout = Duration::from_millis(self.config.ice_timeout_ms);
        let mut ice = IceAgent::new(
            Instant::now(),
            IceAgentConfig {
                mode: self.config.ice_mode,
                initial_role,
                session_tag: self.alloc_session_tag(),
                establish_timeout: consent_timeout.min(Duration::from_secs(15)),
                consent_timeout,
                ice_servers: self.resolved_ice_servers.clone(),
            },
        );
        ice.add_local_host_candidates(candidate_ips, udp_port, tcp_port);
        ice
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_whip_publish(
        &mut self,
        req: WhipPublishRequest,
        candidate_ips: &[IpAddr],
        udp_port: u16,
        tcp_port: Option<u16>,
        udp_sockets: BoundUdpSockets,
        notify_tx: mpsc::UnboundedSender<SessionNotify>,
    ) -> WebRtcServerResult<WhipPublishResponse> {
        let stream_id = StreamIdentifier {
            app: req.app,
            stream_name: req.stream_name,
        };
        let stream_key = stream_id.to_string();

        let mut ice = self.new_session_ice(Some(&req.offer_sdp), candidate_ips, udp_port, tcp_port);
        let session_tag = ice.session_tag();

        let negotiated = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &req.offer_sdp,
            local_ufrag: ice.local_ufrag(),
            local_pwd: ice.local_pwd(),
            cert_fingerprint: &self.cert.sha256_fingerprint,
            candidate_ips,
            udp_port,
            tcp_port,
            ice_mode: self.config.ice_mode,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })?;
        ice.set_remote_credentials(
            negotiated.remote_ufrag.clone(),
            negotiated.remote_pwd.clone(),
        );

        let session_id = Uuid::new_v4().to_string();
        let track_ids = StreamTrackIds {
            complete: true,
            announced_audio_codec: negotiated
                .audio
                .as_ref()
                .map(|_| codec_common::audio::AudioCodecCommon::OPUS),
            video_msids: negotiated
                .video
                .as_ref()
                .map(|t| {
                    t.msids
                        .iter()
                        .map(|m| (m.id.clone(), m.appdata.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            audio_msids: negotiated
                .audio
                .as_ref()
                .map(|t| {
                    t.msids
                        .iter()
                        .map(|m| (m.id.clone(), m.appdata.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            simulcast_rids: negotiated
                .video
                .as_ref()
                .map(|t| t.simulcast_layers.iter().map(|l| l.rid.clone()).collect())
                .unwrap_or_default(),
            announced_video_codec: negotiated
                .video
                .as_ref()
                .map(|t| codec_common::video::VideoCodecCommon::from(t.codec)),
        };

        let (res_tx, res_rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::Publish {
                protocol: PublishProtocol::WebRTC,
                stream_id: stream_id.clone(),
                endpoint: EndpointInfo::new(Some(session_id.clone()), None),
                track_ids: Box::new(track_ids),
                context: req.query_params,
                result_sender: res_tx,
            })
            .map_err(|_| WebRtcServerError::Ice("stream center channel closed".into()))?;
        let pub_resp = res_rx.await.map_err(|_| {
            WebRtcServerError::Ice("stream center publish response dropped".into())
        })??;

        let local_ufrag = ice.local_ufrag().to_owned();
        let etag = local_ufrag.clone();
        let answer_sdp = negotiated.answer_sdp.clone();
        let session_obs = WebRtcSessionObs::register(
            &self.obs_hub,
            session_id.clone(),
            stream_key,
            self.config.ice_mode,
            ice.role(),
            local_ufrag.clone(),
            &negotiated,
            candidate_ips,
            udp_port,
        );

        let (cmd_tx, cmd_rx) = mpsc::channel(512);
        let session = WebRtcSession::new(
            session_id.clone(),
            stream_id,
            ice,
            self.cert.dtls_cert.clone(),
            negotiated,
            udp_sockets,
            self.stream_center_tx.clone(),
            notify_tx,
            cmd_rx,
            StreamHandle::Publish(pub_resp),
            session_obs,
        )?;

        let entry = SessionEntry {
            session_id: session_id.clone(),
            cmd_tx,
        };
        self.ufrag_routes.insert(local_ufrag, entry.clone());
        self.tag_routes.insert(session_tag, entry.clone());
        self.sessions.insert(session_id.clone(), entry);

        self.session_tasks.spawn(session.run());

        Ok(WhipPublishResponse {
            session_id,
            answer_sdp,
            etag,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_whep_play(
        &mut self,
        req: WhepPlayRequest,
        candidate_ips: &[IpAddr],
        udp_port: u16,
        tcp_port: Option<u16>,
        udp_sockets: BoundUdpSockets,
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

        let mut ice =
            self.new_session_ice(req.offer_sdp.as_deref(), candidate_ips, udp_port, tcp_port);
        let session_tag = ice.session_tag();

        let options = stream_center::stream_source::ParsedContext::from(&req.query_params);
        let video = desc.snapshot.for_layer(options.preferred_layer.as_deref());
        let audio = desc.snapshot.audio;
        // WHEP cannot change the advertised codecs after the offer. Restrict the
        // plan to observed or signaled tracks and let an early caller retry.
        let has_video = !options.audio_only
            && video.codec().is_some_and(|codec| {
                rtp_formats::payload_types::RtpVideoCodec::try_from(codec).is_ok()
            });
        let has_audio = !options.video_only
            && audio.codec() == Some(codec_common::audio::AudioCodecCommon::OPUS);
        if !has_video && !has_audio {
            return Err(WebRtcServerError::Negotiation(
                "no compatible source tracks available".into(),
            ));
        }

        let whep_msid = WhepMsidConfig {
            default_stream_id: Some(format!("{}-{}", stream_id.app, stream_id.stream_name)),
            video_msids: desc
                .track_ids
                .video_msids
                .into_iter()
                .map(|(id, appdata)| Msid::new(id, appdata))
                .collect(),
            audio_msids: desc
                .track_ids
                .audio_msids
                .into_iter()
                .map(|(id, appdata)| Msid::new(id, appdata))
                .collect(),
            preferred_video_codec: video.codec(),
        };

        let negotiated = match req.offer_sdp.as_deref() {
            Some(offer_sdp) => negotiate_sdp(NegotiateParams {
                role: SessionRole::WhepPlay,
                offer_sdp,
                local_ufrag: ice.local_ufrag(),
                local_pwd: ice.local_pwd(),
                cert_fingerprint: &self.cert.sha256_fingerprint,
                candidate_ips,
                udp_port,
                tcp_port,
                ice_mode: self.config.ice_mode,
                has_video,
                has_audio,
                whep_msid,
            })?,
            None => generate_whep_offer(WhepOfferParams {
                local_ufrag: ice.local_ufrag(),
                local_pwd: ice.local_pwd(),
                cert_fingerprint: &self.cert.sha256_fingerprint,
                candidate_ips,
                udp_port,
                tcp_port,
                ice_mode: self.config.ice_mode,
                has_video,
                has_audio,
                whep_msid,
            })?,
        };

        // Do not allocate a subscriber until negotiation succeeds. A change of
        // publication or decoder during negotiation invalidates the advertised SDP.
        let mut context = req.query_params;
        if negotiated.audio.is_none() {
            context.insert("videoOnly".into(), String::new());
        }
        if negotiated.video.is_none() {
            context.insert("audioOnly".into(), String::new());
        }
        let (sub_tx, sub_rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::Subscribe {
                stream_id: stream_id.clone(),
                protocol: PlayProtocol::WebRTC,
                endpoint: EndpointInfo::new(Some(session_id.clone()), None),
                context,
                result_sender: sub_tx,
            })
            .map_err(|_| WebRtcServerError::Ice("stream center channel closed".into()))?;
        let sub_resp = sub_rx
            .await
            .map_err(|_| WebRtcServerError::Ice("stream center subscribe dropped".into()))??;

        let selected = sub_resp.selected_layer.as_deref();
        let latest_video = sub_resp.snapshot.for_layer(selected);
        let described_video = desc.snapshot.for_layer(selected);
        if sub_resp.snapshot.publication_id != desc.snapshot.publication_id
            || (negotiated.video.is_some()
                && (!track_matches_offer(described_video, latest_video)
                    || video.codec() != latest_video.codec()))
            || (negotiated.audio.is_some() && !track_matches_offer(audio, sub_resp.snapshot.audio))
        {
            return Err(WebRtcServerError::Negotiation(
                "stream changed during negotiation, retry playback".into(),
            ));
        }

        ice.set_remote_credentials(
            negotiated.remote_ufrag.clone(),
            negotiated.remote_pwd.clone(),
        );

        let local_ufrag = ice.local_ufrag().to_owned();
        let etag = local_ufrag.clone();
        let sdp = negotiated.answer_sdp.clone();
        let session_obs = WebRtcSessionObs::register(
            &self.obs_hub,
            session_id.clone(),
            stream_key,
            self.config.ice_mode,
            ice.role(),
            local_ufrag.clone(),
            &negotiated,
            candidate_ips,
            udp_port,
        );

        let has_simulcast = !sub_resp.available_layers.is_empty();
        let (cmd_tx, cmd_rx) = mpsc::channel(512);
        let session = WebRtcSession::new(
            session_id.clone(),
            stream_id,
            ice,
            self.cert.dtls_cert.clone(),
            negotiated,
            udp_sockets,
            self.stream_center_tx.clone(),
            notify_tx,
            cmd_rx,
            StreamHandle::Subscribe(Box::new(sub_resp)),
            session_obs,
        )?;

        let entry = SessionEntry {
            session_id: session_id.clone(),
            cmd_tx,
        };
        self.ufrag_routes.insert(local_ufrag, entry.clone());
        self.tag_routes.insert(session_tag, entry.clone());
        self.sessions.insert(session_id.clone(), entry);

        self.session_tasks.spawn(session.run());

        Ok(WhepPlayResponse {
            session_id,
            sdp,
            etag,
            has_simulcast,
        })
    }

    fn handle_select_layer(
        &self,
        req: WebRtcSelectLayerRequest,
        responder: oneshot::Sender<Result<WebRtcSelectLayerResponse, WebRtcSignalingError>>,
    ) {
        let Some(entry) = self.sessions.get(&req.session_id) else {
            let _ = responder.send(Err(WebRtcSignalingError::NotFound(format!(
                "session not found: {}",
                req.session_id
            ))));
            return;
        };

        if let Err(
            mpsc::error::TrySendError::Closed(SessionCommand::SelectLayer { responder, .. })
            | mpsc::error::TrySendError::Full(SessionCommand::SelectLayer { responder, .. }),
        ) = entry.cmd_tx.try_send(SessionCommand::SelectLayer {
            encoding_id: req.encoding_id,
            responder,
        }) {
            let _ = responder.send(Err(WebRtcSignalingError::NotFound(format!(
                "session closed: {}",
                req.session_id
            ))));
        }
    }

    fn handle_patch_session(
        &self,
        req: WebRtcPatchSessionRequest,
        responder: oneshot::Sender<
            Result<
                server_utils::contracts::webrtc::WebRtcPatchSessionResponse,
                WebRtcSignalingError,
            >,
        >,
    ) {
        let Some(entry) = self.sessions.get(&req.session_id) else {
            let _ = responder.send(Err(WebRtcSignalingError::NotFound(format!(
                "session not found: {}",
                req.session_id
            ))));
            return;
        };

        if let Err(
            mpsc::error::TrySendError::Closed(SessionCommand::Patch { responder, .. })
            | mpsc::error::TrySendError::Full(SessionCommand::Patch { responder, .. }),
        ) = entry.cmd_tx.try_send(SessionCommand::Patch {
            if_match: req.if_match,
            payload: req.payload,
            responder,
        }) {
            let _ = responder.send(Err(WebRtcSignalingError::NotFound(format!(
                "session closed: {}",
                req.session_id
            ))));
        }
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
            SessionNotify::UfragRotated {
                session_id,
                new_ufrag,
            } => {
                if let Some(entry) = self.sessions.get(&session_id).cloned() {
                    self.ufrag_routes.insert(new_ufrag, entry);
                }
            }
            SessionNotify::UfragRetired {
                session_id,
                old_ufrag,
            } => {
                if self
                    .ufrag_routes
                    .get(&old_ufrag)
                    .is_some_and(|e| e.session_id == session_id)
                {
                    self.ufrag_routes.remove(&old_ufrag);
                }
            }
            SessionNotify::Closed {
                session_id,
                session_tag,
                ufrags,
                peer_addr,
            } => {
                self.sessions.remove(&session_id);
                self.tag_routes.remove(&session_tag);
                for u in ufrags {
                    if self
                        .ufrag_routes
                        .get(&u)
                        .is_some_and(|e| e.session_id == session_id)
                    {
                        self.ufrag_routes.remove(&u);
                    }
                }
                self.ufrag_routes.retain(|_, v| v.session_id != session_id);
                self.tcp_routes.retain(|_, v| v.session_id != session_id);
                if let Some(addr) = peer_addr
                    && self
                        .addr_routes
                        .get(&addr)
                        .is_some_and(|e| e.session_id == session_id)
                {
                    self.addr_routes.remove(&addr);
                }
                self.addr_routes.retain(|_, v| v.session_id != session_id);
            }
        }
    }
}

fn sdp_contains_ice_lite(sdp: &str) -> bool {
    sdp.lines().any(|line| line.trim() == "a=ice-lite")
}

async fn recv_udp_opt(
    sock: Option<&UdpSocket>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    match sock {
        Some(s) => s.recv_from(buf).await,
        None => pending().await,
    }
}

async fn accept_tcp_opt(
    listener: Option<&TcpListener>,
) -> std::io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(l) => l.accept().await,
        None => pending().await,
    }
}

async fn ice_tcp_connection(
    conn_id: u64,
    stream: TcpStream,
    peer_addr: SocketAddr,
    mux_tx: mpsc::Sender<TcpMuxEvent>,
) {
    let _ = stream.set_nodelay(true);
    let mut framed = Framed::new(stream, Rfc4571Framed::default());
    let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(TCP_OUTBOUND_QUEUE_CAP);

    // Enforce 5-second initial frame deadline to prevent unauthenticated slowloris sockets.
    let first_frame = match time::timeout(TCP_FIRST_PACKET_TIMEOUT, framed.next()).await {
        Ok(Some(Ok(frame))) => frame,
        _ => return,
    };

    if mux_tx
        .send(TcpMuxEvent::Packet(IncomingPacket {
            transport_id: TransportId::Tcp(conn_id),
            src_addr: peer_addr,
            tcp_tx: Some(out_tx.clone()),
            data: first_frame.to_vec(),
        }))
        .await
        .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            inbound = framed.next() => {
                match inbound {
                    Some(Ok(frame)) => {
                        if mux_tx
                            .send(TcpMuxEvent::Packet(IncomingPacket {
                                transport_id: TransportId::Tcp(conn_id),
                                src_addr: peer_addr,
                                tcp_tx: None,
                                data: frame.to_vec(),
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Err(_)) | None => break,
                }
            }
            outbound = out_rx.recv() => {
                match outbound {
                    Some(bytes) => {
                        if framed.send(bytes).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    let _ = mux_tx.send(TcpMuxEvent::Closed(conn_id)).await;
}

fn map_server_error_to_signaling(err: WebRtcServerError) -> WebRtcSignalingError {
    match err {
        WebRtcServerError::StreamCenter(StreamCenterError::DuplicateStream(id)) => {
            WebRtcSignalingError::Conflict(format!("stream is already publishing: {id}"))
        }
        WebRtcServerError::StreamCenter(StreamCenterError::StreamNotFound(id)) => {
            WebRtcSignalingError::NotFound(format!("stream not found: {id}"))
        }
        WebRtcServerError::StreamCenter(StreamCenterError::InvalidLayer(layer)) => {
            WebRtcSignalingError::BadRequest(format!("invalid simulcast layer: {layer}"))
        }
        WebRtcServerError::SessionNotFound(id) => {
            WebRtcSignalingError::NotFound(format!("session not found: {id}"))
        }
        WebRtcServerError::Negotiation(msg) => WebRtcSignalingError::BadRequest(msg),
        WebRtcServerError::Sdp(err) => WebRtcSignalingError::BadRequest(err.to_string()),
        other => WebRtcSignalingError::Internal(other.to_string()),
    }
}
