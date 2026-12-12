//! Async dual-backend WebRTC WHIP (push) & WHEP (pull) client (`WebRtcClient`).
//!
//! Supports:
//! - Compile-time selectable `HyperHttpBackend` (default) and zero-`hyper` `NativeHttp1Backend`
//! - HTTP & HTTPS (`rustls` TLS 1.3) signaling with `Basic` / `Bearer` / RFC 7616 `Digest` auth
//! - RFC 9725 `OPTIONS` / `POST` `Link: <...>; rel="ice-server"` discovery (STUN `srflx` & TURN `relay`)
//! - WHEP Client-Offer (`POST application/sdp`) and WHEP Server-Offer (empty `POST` + `PATCH application/sdp`)
//! - Trickle ICE (`PATCH application/trickle-ice-sdpfrag`) & Zero-Downtime ICE Restart (with optional UDP port rebind)
//! - Single-layer & multi-layer RFC 8851/8853 Simulcast WHIP publishing + WHEP `/layer` switching
//! - Dual-Stack UDP, Full-ICE TURN Relay (`RelayOnly` or automatic), and RFC 6544 / RFC 4571 `ICE-TCP`

use std::{
    collections::{HashMap, HashSet},
    future::pending,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use client_utils::{
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection,
        HttpMethod,
    },
    sink::{ClientControl, MediaSink, TokioMpscMediaSink},
    tap::{NoopTap, TapDir, TapEvent, TapSignalingEvent, WireTap},
};
use futures::{SinkExt, StreamExt};
use iana_formats::media_types::MIME_APPLICATION_TRICKLE_ICE_SDPFRAG;
use media_core::MediaFrame;
use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use rtp_session::clock::ClockAnchor;
use serde_json::json;
use tokio::{
    net::{TcpStream, UdpSocket},
    sync::mpsc,
    time,
};
use tokio_util::{bytes::Bytes, codec::Framed};
use url::Url;
use webrtc_formats::{
    rfc4571::Rfc4571Framed,
    sdp_extension::{rfc8445::Candidate, rfc8840::TrickleIceSdpFrag},
};
use webrtc_proto::{
    cert::WebRtcCertificate,
    ice::{IceAgent, IceAgentConfig, IceRole},
    negotiate::{
        WhepClientAnswerParams, WhepClientOfferParams, WhipClientOfferParams,
        WhipSimulcastLayerSpec, apply_client_offer_answer, build_client_local_candidates,
        build_whep_client_offer, build_whip_client_offer, negotiate_whep_server_offer_as_client,
    },
    transport::{
        BoundUdpSockets, TransportId, bind_dual_stack_udp, detect_default_candidate_ips,
        resolve_ice_servers,
    },
    types::{IceMode, IceServerConfig, find_link_uri_by_rel},
};

use crate::{
    engine::{ClientTransmit, WebRtcClientEngine, WebRtcClientEvent},
    errors::{WebRtcClientError, WebRtcClientResult},
};

const MIME_APPLICATION_SDP: &str = "application/sdp";
const MIME_APPLICATION_JSON: &str = "application/json";
const WHEP_EXT_LAYER_REL: &str = "urn:ietf:params:whep:ext:core:layer";
const MAX_SIGNALING_BODY_BYTES: usize = 256 * 1024;
const TCP_OUTBOUND_QUEUE_CAP: usize = 256;

/// ICE candidate gathering & transport selection policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IceTransportPolicy {
    /// Gather UDP (`host`, STUN `srflx`, TURN `relay`) and fall back to active `ICE-TCP` if no UDP path exists.
    #[default]
    UdpAndTcp,
    /// Gather and use UDP candidates only (`host`, STUN `srflx`, TURN `relay`).
    UdpOnly,
    /// Force RFC 6544 / RFC 4571 active `ICE-TCP` transport (`tcptype active` -> server `tcptype passive`).
    TcpOnly,
    /// W3C `iceTransportPolicy: "relay"` — suppress local `host` candidates and route 100% of media via TURN relay.
    RelayOnly,
}

/// WHEP SDP Offer/Answer signaling mode (`draft-ietf-wish-whep` §4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WhepSignalingMode {
    /// Standard Client-Offer WHEP: `POST` with `Content-Type: application/sdp` -> `201 Created` Answer SDP.
    #[default]
    ClientOffer,
    /// Server-Offer WHEP: empty `POST` -> `201 Created` Server Offer SDP -> `PATCH application/sdp` Client Answer.
    ServerOffer,
}

/// Extended session control commands for active WHIP/WHEP client sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebRtcControl {
    /// Standard cross-protocol control (`Stop`, `RequestKeyFrame`, `SelectLayer`).
    Client(ClientControl),
    /// Perform an RFC 9725 §4.2 zero-downtime ICE Restart on the current UDP socket.
    IceRestart,
    /// Bind a brand-new local ephemeral UDP port (simulating NAT rebinding / network migration)
    /// and perform an RFC 9725 §4.2 zero-downtime ICE Restart.
    RebindUdpAndRestart,
}

impl From<ClientControl> for WebRtcControl {
    fn from(c: ClientControl) -> Self {
        Self::Client(c)
    }
}

/// Explicit track & Simulcast configuration for [`WebRtcClient::push_with_spec`].
#[derive(Default)]
pub struct WhipPublishSpec {
    pub stream_id: Option<String>,
    pub video_codec: Option<RtpVideoCodec>,
    pub video_fmtp: Option<String>,
    pub simulcast_layers: Vec<WhipSimulcastLayerSpec>,
    pub audio_codec: Option<RtpAudioCodec>,
    /// Optional notification channel receiving `Some(rid)` or `None` whenever the server sends RTCP `PLI`/`FIR`.
    pub keyframe_request_tx: Option<mpsc::UnboundedSender<Option<String>>>,
}

#[derive(Debug, Clone)]
pub struct WebRtcClientConfig {
    pub http: HttpClientConfig,
    pub bind_address: String,
    pub candidate_ips: Vec<IpAddr>,
    pub ice_servers: Vec<IceServerConfig>,
    /// Issue an RFC 9725 `OPTIONS` preflight request to discover `Link: rel="ice-server"` before Offer generation.
    pub preflight_options: bool,
    pub transport_policy: IceTransportPolicy,
    pub whep_mode: WhepSignalingMode,
    pub preferred_video_codec: Option<RtpVideoCodec>,
    pub want_video: bool,
    pub want_audio: bool,
    pub enable_video_rtx: bool,
    pub trickle_ice: bool,
    pub ice_timeout: Duration,
    pub mtu: usize,
}

impl Default for WebRtcClientConfig {
    fn default() -> Self {
        Self {
            http: HttpClientConfig::default(),
            bind_address: "127.0.0.1".to_owned(),
            candidate_ips: vec![IpAddr::from([127, 0, 0, 1])],
            ice_servers: Vec::new(),
            preflight_options: false,
            transport_policy: IceTransportPolicy::UdpAndTcp,
            whep_mode: WhepSignalingMode::ClientOffer,
            preferred_video_codec: None,
            want_video: true,
            want_audio: true,
            enable_video_rtx: true,
            trickle_ice: true,
            ice_timeout: Duration::from_secs(15),
            mtu: 1200,
        }
    }
}

impl WebRtcClientConfig {
    /// Populate `candidate_ips` from active host NICs via [`detect_default_candidate_ips`] and bind on `0.0.0.0`.
    pub fn with_auto_host_interfaces(mut self) -> Self {
        self.bind_address = "0.0.0.0".to_owned();
        self.candidate_ips = detect_default_candidate_ips();
        self
    }
}

struct ActiveSignalingResource {
    resource_url: Url,
    etag: Option<String>,
    layer_url: Option<Url>,
}

enum TcpInboundEvent {
    Frame {
        conn_id: u64,
        peer_addr: SocketAddr,
        data: Vec<u8>,
    },
    Closed(u64),
}

/// Dual-backend WebRTC WHIP (push) & WHEP (pull) client with zero-cost [`WireTap`] introspection.
pub struct WebRtcClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    config: WebRtcClientConfig,
    http: HttpClient<B>,
    tap: Arc<Mutex<T>>,
}

impl Default for WebRtcClient<DefaultHttpBackend, NoopTap> {
    fn default() -> Self {
        Self::new(WebRtcClientConfig::default())
    }
}

impl WebRtcClient<DefaultHttpBackend, NoopTap> {
    pub fn new(config: WebRtcClientConfig) -> Self {
        Self::with_backend(config)
    }
}

impl<B: HttpClientBackend> WebRtcClient<B, NoopTap> {
    pub fn with_backend(config: WebRtcClientConfig) -> Self {
        let http = HttpClient::new(config.http.clone());
        Self {
            config,
            http,
            tap: Arc::new(Mutex::new(NoopTap)),
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> WebRtcClient<B, T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> WebRtcClient<B, T2> {
        WebRtcClient {
            config: self.config,
            http: self.http,
            tap: Arc::new(Mutex::new(tap)),
        }
    }

    pub fn config(&self) -> &WebRtcClientConfig {
        &self.config
    }

    pub fn shared_tap(&self) -> Arc<Mutex<T>> {
        self.tap.clone()
    }

    /// Pull media from a WHEP endpoint into a `tokio::sync::mpsc::Sender<MediaFrame>` (`StreamCenter` bridge).
    pub async fn pull(
        &self,
        url: &str,
        frame_tx: mpsc::Sender<MediaFrame>,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> WebRtcClientResult<()> {
        let mut sink = TokioMpscMediaSink::new(frame_tx);
        self.pull_into_sink(url, &mut sink, control_rx).await
    }

    /// Pull media from a WHEP endpoint into any runtime-isolated [`MediaSink`].
    pub async fn pull_into_sink<S: MediaSink>(
        &self,
        url: &str,
        sink: &mut S,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> WebRtcClientResult<()> {
        let mapped_rx = control_rx.map(spawn_control_adapter);
        self.pull_with_webrtc_control(url, sink, mapped_rx).await
    }

    /// Pull media from a WHEP endpoint with full [`WebRtcControl`] support (including live ICE Restart).
    pub async fn pull_with_webrtc_control<S: MediaSink>(
        &self,
        url: &str,
        sink: &mut S,
        mut control_rx: Option<mpsc::Receiver<WebRtcControl>>,
    ) -> WebRtcClientResult<()> {
        let target_url = Url::parse(url)?;
        let discovered_ice_servers = self.discover_ice_servers(&target_url).await?;
        let cert = WebRtcCertificate::generate()?;

        let (mut udp_sockets, mut prev_udp_sockets) = self.bind_initial_udp()?;
        let active_ips = self.effective_ips_for_sockets(udp_sockets.as_ref());
        let mut ice = self.build_initial_ice_agent(
            Instant::now(),
            IceRole::Controlling,
            &active_ips,
            udp_sockets.as_ref(),
        );

        let local_sdp_cands = self.build_initial_sdp_candidates(&active_ips, udp_sockets.as_ref());

        let (negotiated, mut resource, post_ice_servers) = match self.config.whep_mode {
            WhepSignalingMode::ClientOffer => {
                let mut neg = build_whep_client_offer(WhepClientOfferParams {
                    local_ufrag: ice.local_ufrag(),
                    local_pwd: ice.local_pwd(),
                    cert_fingerprint: &cert.sha256_fingerprint,
                    local_candidates: &local_sdp_cands,
                    want_video: self.config.want_video,
                    want_audio: self.config.want_audio,
                    preferred_video_codec: self.config.preferred_video_codec,
                    enable_trickle: self.config.trickle_ice,
                })?;
                self.emit_sdp_tap("whep-offer", TapDir::Tx, &neg.local_sdp);

                let (res, answer_sdp, post_ice_servers) = self
                    .post_sdp_offer(&target_url, Some(&neg.local_sdp))
                    .await?;
                self.emit_sdp_tap("whep-answer", TapDir::Rx, &answer_sdp);
                apply_client_offer_answer(&mut neg, &answer_sdp)?;
                (neg, res, post_ice_servers)
            }
            WhepSignalingMode::ServerOffer => {
                let (res, server_offer_sdp, post_ice_servers) =
                    self.post_sdp_offer(&target_url, None).await?;
                self.emit_sdp_tap("whep-server-offer", TapDir::Rx, &server_offer_sdp);

                let neg = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
                    server_offer_sdp: &server_offer_sdp,
                    local_ufrag: ice.local_ufrag(),
                    local_pwd: ice.local_pwd(),
                    cert_fingerprint: &cert.sha256_fingerprint,
                    local_candidates: &local_sdp_cands,
                    want_video: self.config.want_video,
                    want_audio: self.config.want_audio,
                })?;
                ice.set_role(if neg.remote_ice_lite {
                    IceRole::Controlling
                } else {
                    IceRole::Controlled
                });
                self.emit_sdp_tap("whep-client-answer", TapDir::Tx, &neg.local_sdp);
                self.patch_sdp_answer(&res, &neg.local_sdp).await?;
                (neg, res, post_ice_servers)
            }
        };

        if negotiated.video.is_none() && negotiated.audio.is_none() {
            let _ = self.delete_resource(&resource).await;
            return Err(WebRtcClientError::NoSupportedMediaTracks);
        }

        self.configure_ice_servers(&mut ice, discovered_ice_servers, post_ice_servers)
            .await;
        let now = Instant::now();
        let mut engine = WebRtcClientEngine::new(
            now,
            ClockAnchor::now(),
            ice,
            cert,
            negotiated,
            self.config.mtu,
            self.tap.clone(),
        )?;

        let (tcp_tx_ev, mut tcp_rx_ev) = mpsc::channel::<TcpInboundEvent>(256);
        let mut tcp_senders: HashMap<u64, mpsc::Sender<Bytes>> = HashMap::new();
        let mut connected_tcp_remotes: HashSet<SocketAddr> = HashSet::new();
        let mut next_tcp_conn_id = 1u64;

        self.maybe_connect_tcp_candidates(
            &mut engine,
            &mut tcp_senders,
            &mut connected_tcp_remotes,
            &mut next_tcp_conn_id,
            &tcp_tx_ev,
            false,
        )
        .await?;
        let mut tcp_fallback_at = self.arm_tcp_fallback_deadline(&engine, &connected_tcp_remotes);

        let mut pending_trickle = Vec::new();
        drain_transmits(&mut engine, udp_sockets.as_ref(), &tcp_senders).await;
        let sink_open = drain_whep_events(&mut engine, sink, &mut pending_trickle).await?;
        if !pending_trickle.is_empty() && self.config.trickle_ice {
            let sdpfrag = build_trickle_sdpfrag(&engine, std::mem::take(&mut pending_trickle));
            let _ = self.send_trickle_sdpfrag(&resource, sdpfrag).await;
        }
        if !sink_open {
            let _ = self.delete_resource(&resource).await;
            return Ok(());
        }

        let mut buf_v4 = vec![0u8; 65536];
        let mut buf_v6 = vec![0u8; 65536];
        let mut prev_buf_v4 = vec![0u8; 65536];

        while !engine.is_closed() {
            if engine.ice().selected_pair().is_some() {
                tcp_fallback_at = None;
            }
            let deadline = merge_deadlines(engine.poll_timeout(), tcp_fallback_at);

            tokio::select! {
                biased;

                ctrl = recv_control_opt(control_rx.as_mut()) => {
                    match ctrl {
                        Some(WebRtcControl::Client(ClientControl::Stop)) | None => {
                            break;
                        }
                        Some(WebRtcControl::Client(ClientControl::RequestKeyFrame)) => {
                            engine.request_keyframe(Instant::now())?;
                        }
                        Some(WebRtcControl::Client(ClientControl::SelectLayer(rid))) => {
                            self.select_whep_layer(&resource, &rid).await?;
                        }
                        Some(WebRtcControl::IceRestart) => {
                            let req_body = engine.prepare_ice_restart(Instant::now(), None).to_sdpfrag_string();
                            let resp_body = self.exchange_ice_restart_http(&mut resource, req_body).await?;
                            if !resp_body.trim().is_empty() {
                                engine.apply_ice_restart_response(Instant::now(), &resp_body)?;
                                tcp_fallback_at =
                                    self.arm_tcp_fallback_deadline(&engine, &connected_tcp_remotes);
                            }
                        }
                        Some(WebRtcControl::RebindUdpAndRestart) => {
                            if self.config.transport_policy != IceTransportPolicy::TcpOnly {
                                let rebound = bind_dual_stack_udp(&self.config.bind_address, 0)?;
                                let new_port = rebound.port;
                                let ips = self.effective_ips_for_sockets(Some(&rebound));
                                prev_udp_sockets = udp_sockets.replace(rebound);
                                let req_body = engine
                                    .prepare_ice_restart(Instant::now(), Some((&ips, new_port)))
                                    .to_sdpfrag_string();
                                let resp_body = self.exchange_ice_restart_http(&mut resource, req_body).await?;
                                if !resp_body.trim().is_empty() {
                                    engine.apply_ice_restart_response(Instant::now(), &resp_body)?;
                                    tcp_fallback_at =
                                        self.arm_tcp_fallback_deadline(&engine, &connected_tcp_remotes);
                                }
                            }
                        }
                    }
                }
                res4 = recv_udp_opt(udp_sockets.as_ref().and_then(|s| s.v4.as_deref()), &mut buf_v4) => {
                    let (n, src) = res4?;
                    engine.handle_packet(Instant::now(), TransportId::UdpV4, src, &buf_v4[..n])?;
                }
                res6 = recv_udp_opt(udp_sockets.as_ref().and_then(|s| s.v6.as_deref()), &mut buf_v6) => {
                    let (n, src) = res6?;
                    engine.handle_packet(Instant::now(), TransportId::UdpV6, src, &buf_v6[..n])?;
                }
                res_prev = recv_udp_opt(prev_udp_sockets.as_ref().and_then(|s| s.v4.as_deref()), &mut prev_buf_v4) => {
                    let (n, src) = res_prev?;
                    engine.handle_packet(Instant::now(), TransportId::UdpV4, src, &prev_buf_v4[..n])?;
                }
                Some(tcp_ev) = tcp_rx_ev.recv() => {
                    match tcp_ev {
                        TcpInboundEvent::Frame { conn_id, peer_addr, data } => {
                            engine.handle_packet(Instant::now(), TransportId::Tcp(conn_id), peer_addr, &data)?;
                        }
                        TcpInboundEvent::Closed(conn_id) => {
                            tcp_senders.remove(&conn_id);
                        }
                    }
                }
                () = sleep_until_opt(deadline) => {
                    engine.handle_timeout(Instant::now())?;
                }
            }

            if let Some(fb) = tcp_fallback_at
                && Instant::now() >= fb
                && engine.ice().selected_pair().is_none()
            {
                tcp_fallback_at = None;
                self.maybe_connect_tcp_candidates(
                    &mut engine,
                    &mut tcp_senders,
                    &mut connected_tcp_remotes,
                    &mut next_tcp_conn_id,
                    &tcp_tx_ev,
                    true,
                )
                .await?;
            }

            drain_transmits(&mut engine, udp_sockets.as_ref(), &tcp_senders).await;
            let keep_going = drain_whep_events(&mut engine, sink, &mut pending_trickle).await?;
            if !pending_trickle.is_empty() && self.config.trickle_ice {
                let sdpfrag = build_trickle_sdpfrag(&engine, std::mem::take(&mut pending_trickle));
                let _ = self.send_trickle_sdpfrag(&resource, sdpfrag).await;
            }
            if !keep_going {
                break;
            }
        }

        let _ = self.delete_resource(&resource).await;
        Ok(())
    }

    /// Push live `MediaFrame`s to a WHIP endpoint, automatically probing initial frames to discover
    /// video/audio codecs and optional Simulcast `video_layer()` `rid`s.
    pub async fn push(
        &self,
        url: &str,
        mut frame_rx: mpsc::Receiver<MediaFrame>,
        control_rx: Option<mpsc::Receiver<ClientControl>>,
    ) -> WebRtcClientResult<()> {
        let (probed_spec, buffered_frames) = probe_initial_whip_frames(&mut frame_rx).await?;
        let mapped_ctrl = control_rx.map(spawn_control_adapter);
        self.push_internal(url, probed_spec, buffered_frames, frame_rx, mapped_ctrl)
            .await
    }

    /// Push live `MediaFrame`s to a WHIP endpoint using an explicit [`WhipPublishSpec`] (e.g. 3-layer
    /// Simulcast with resolution restrictions and `PLI`/`FIR` keyframe callbacks).
    pub async fn push_with_spec(
        &self,
        url: &str,
        spec: WhipPublishSpec,
        frame_rx: mpsc::Receiver<MediaFrame>,
        control_rx: Option<mpsc::Receiver<WebRtcControl>>,
    ) -> WebRtcClientResult<()> {
        self.push_internal(url, spec, Vec::new(), frame_rx, control_rx)
            .await
    }

    async fn push_internal(
        &self,
        url: &str,
        mut spec: WhipPublishSpec,
        mut pending_frames: Vec<MediaFrame>,
        mut frame_rx: mpsc::Receiver<MediaFrame>,
        mut control_rx: Option<mpsc::Receiver<WebRtcControl>>,
    ) -> WebRtcClientResult<()> {
        let target_url = Url::parse(url)?;
        let discovered_ice_servers = self.discover_ice_servers(&target_url).await?;
        let cert = WebRtcCertificate::generate()?;

        let (mut udp_sockets, mut prev_udp_sockets) = self.bind_initial_udp()?;
        let active_ips = self.effective_ips_for_sockets(udp_sockets.as_ref());
        let mut ice = self.build_initial_ice_agent(
            Instant::now(),
            IceRole::Controlling,
            &active_ips,
            udp_sockets.as_ref(),
        );
        let local_sdp_cands = self.build_initial_sdp_candidates(&active_ips, udp_sockets.as_ref());

        let stream_id = spec
            .stream_id
            .take()
            .unwrap_or_else(|| "yams-whip-stream".to_owned());
        let mut negotiated = build_whip_client_offer(WhipClientOfferParams {
            local_ufrag: ice.local_ufrag(),
            local_pwd: ice.local_pwd(),
            cert_fingerprint: &cert.sha256_fingerprint,
            local_candidates: &local_sdp_cands,
            stream_id: &stream_id,
            video_codec: spec.video_codec,
            video_fmtp: spec.video_fmtp.clone(),
            enable_video_rtx: self.config.enable_video_rtx,
            simulcast_layers: &spec.simulcast_layers,
            audio_codec: spec.audio_codec,
            enable_trickle: self.config.trickle_ice,
        })?;
        self.emit_sdp_tap("whip-offer", TapDir::Tx, &negotiated.local_sdp);

        let (mut resource, answer_sdp, post_ice_servers) = self
            .post_sdp_offer(&target_url, Some(&negotiated.local_sdp))
            .await?;
        self.emit_sdp_tap("whip-answer", TapDir::Rx, &answer_sdp);
        apply_client_offer_answer(&mut negotiated, &answer_sdp)?;
        self.configure_ice_servers(&mut ice, discovered_ice_servers, post_ice_servers)
            .await;

        let mut engine = WebRtcClientEngine::new(
            Instant::now(),
            ClockAnchor::now(),
            ice,
            cert,
            negotiated,
            self.config.mtu,
            self.tap.clone(),
        )?;

        // Pre-feed any `VideoConfig` frames immediately so packetizers cache SPS/PPS/VPS/OBU headers.
        for f in &pending_frames {
            if matches!(f, MediaFrame::VideoConfig { .. }) {
                engine.push_media_frame(Instant::now(), f.clone())?;
            }
        }
        pending_frames.retain(|f| !matches!(f, MediaFrame::VideoConfig { .. }));

        let (tcp_tx_ev, mut tcp_rx_ev) = mpsc::channel::<TcpInboundEvent>(256);
        let mut tcp_senders: HashMap<u64, mpsc::Sender<Bytes>> = HashMap::new();
        let mut connected_tcp_remotes: HashSet<SocketAddr> = HashSet::new();
        let mut next_tcp_conn_id = 1u64;

        self.maybe_connect_tcp_candidates(
            &mut engine,
            &mut tcp_senders,
            &mut connected_tcp_remotes,
            &mut next_tcp_conn_id,
            &tcp_tx_ev,
            false,
        )
        .await?;
        let mut tcp_fallback_at = self.arm_tcp_fallback_deadline(&engine, &connected_tcp_remotes);

        let mut pending_trickle = Vec::new();
        drain_transmits(&mut engine, udp_sockets.as_ref(), &tcp_senders).await;
        drain_whip_events(
            &mut engine,
            &mut pending_trickle,
            spec.keyframe_request_tx.as_ref(),
        );
        if !pending_trickle.is_empty() && self.config.trickle_ice {
            let sdpfrag = build_trickle_sdpfrag(&engine, std::mem::take(&mut pending_trickle));
            let _ = self.send_trickle_sdpfrag(&resource, sdpfrag).await;
        }

        let mut buf_v4 = vec![0u8; 65536];
        let mut buf_v6 = vec![0u8; 65536];
        let mut prev_buf_v4 = vec![0u8; 65536];
        let mut media_source_eof = false;

        while !engine.is_closed() {
            if engine.is_srtp_ready() && !pending_frames.is_empty() {
                let now = Instant::now();
                for f in pending_frames.drain(..) {
                    engine.push_media_frame(now, f)?;
                }
                drain_transmits(&mut engine, udp_sockets.as_ref(), &tcp_senders).await;
            }
            if engine.is_srtp_ready() && media_source_eof && pending_frames.is_empty() {
                tokio::task::yield_now().await;
                break;
            }

            if engine.ice().selected_pair().is_some() {
                tcp_fallback_at = None;
            }
            let deadline = merge_deadlines(engine.poll_timeout(), tcp_fallback_at);
            let srtp_ready = engine.is_srtp_ready();

            tokio::select! {
                biased;

                ctrl = recv_control_opt(control_rx.as_mut()) => {
                    match ctrl {
                        Some(WebRtcControl::Client(ClientControl::Stop)) | None => {
                            break;
                        }
                        Some(WebRtcControl::Client(ClientControl::RequestKeyFrame | ClientControl::SelectLayer(_))) => {}
                        Some(WebRtcControl::IceRestart) => {
                            let req_body = engine.prepare_ice_restart(Instant::now(), None).to_sdpfrag_string();
                            let resp_body = self.exchange_ice_restart_http(&mut resource, req_body).await?;
                            if !resp_body.trim().is_empty() {
                                engine.apply_ice_restart_response(Instant::now(), &resp_body)?;
                                tcp_fallback_at =
                                    self.arm_tcp_fallback_deadline(&engine, &connected_tcp_remotes);
                            }
                        }
                        Some(WebRtcControl::RebindUdpAndRestart) => {
                            if self.config.transport_policy != IceTransportPolicy::TcpOnly {
                                let rebound = bind_dual_stack_udp(&self.config.bind_address, 0)?;
                                let new_port = rebound.port;
                                let ips = self.effective_ips_for_sockets(Some(&rebound));
                                prev_udp_sockets = udp_sockets.replace(rebound);
                                let req_body = engine
                                    .prepare_ice_restart(Instant::now(), Some((&ips, new_port)))
                                    .to_sdpfrag_string();
                                let resp_body = self.exchange_ice_restart_http(&mut resource, req_body).await?;
                                if !resp_body.trim().is_empty() {
                                    engine.apply_ice_restart_response(Instant::now(), &resp_body)?;
                                    tcp_fallback_at =
                                        self.arm_tcp_fallback_deadline(&engine, &connected_tcp_remotes);
                                }
                            }
                        }
                    }
                }
                res4 = recv_udp_opt(udp_sockets.as_ref().and_then(|s| s.v4.as_deref()), &mut buf_v4) => {
                    let (n, src) = res4?;
                    engine.handle_packet(Instant::now(), TransportId::UdpV4, src, &buf_v4[..n])?;
                }
                res6 = recv_udp_opt(udp_sockets.as_ref().and_then(|s| s.v6.as_deref()), &mut buf_v6) => {
                    let (n, src) = res6?;
                    engine.handle_packet(Instant::now(), TransportId::UdpV6, src, &buf_v6[..n])?;
                }
                res_prev = recv_udp_opt(prev_udp_sockets.as_ref().and_then(|s| s.v4.as_deref()), &mut prev_buf_v4) => {
                    let (n, src) = res_prev?;
                    engine.handle_packet(Instant::now(), TransportId::UdpV4, src, &prev_buf_v4[..n])?;
                }
                Some(tcp_ev) = tcp_rx_ev.recv() => {
                    match tcp_ev {
                        TcpInboundEvent::Frame { conn_id, peer_addr, data } => {
                            engine.handle_packet(Instant::now(), TransportId::Tcp(conn_id), peer_addr, &data)?;
                        }
                        TcpInboundEvent::Closed(conn_id) => {
                            tcp_senders.remove(&conn_id);
                        }
                    }
                }
                maybe_frame = recv_frame_when_ready(&mut frame_rx, srtp_ready && !media_source_eof) => {
                    match maybe_frame {
                        Some(frame) => {
                            engine.push_media_frame(Instant::now(), frame)?;
                        }
                        None => {
                            media_source_eof = true;
                        }
                    }
                }
                () = sleep_until_opt(deadline) => {
                    engine.handle_timeout(Instant::now())?;
                }
            }

            if let Some(fb) = tcp_fallback_at
                && Instant::now() >= fb
                && engine.ice().selected_pair().is_none()
            {
                tcp_fallback_at = None;
                self.maybe_connect_tcp_candidates(
                    &mut engine,
                    &mut tcp_senders,
                    &mut connected_tcp_remotes,
                    &mut next_tcp_conn_id,
                    &tcp_tx_ev,
                    true,
                )
                .await?;
            }

            drain_transmits(&mut engine, udp_sockets.as_ref(), &tcp_senders).await;
            drain_whip_events(
                &mut engine,
                &mut pending_trickle,
                spec.keyframe_request_tx.as_ref(),
            );
            if !pending_trickle.is_empty() && self.config.trickle_ice {
                let sdpfrag = build_trickle_sdpfrag(&engine, std::mem::take(&mut pending_trickle));
                let _ = self.send_trickle_sdpfrag(&resource, sdpfrag).await;
            }
        }

        let _ = self.delete_resource(&resource).await;
        Ok(())
    }

    fn bind_initial_udp(
        &self,
    ) -> WebRtcClientResult<(Option<BoundUdpSockets>, Option<BoundUdpSockets>)> {
        if self.config.transport_policy == IceTransportPolicy::TcpOnly {
            Ok((None, None))
        } else {
            Ok((
                Some(bind_dual_stack_udp(&self.config.bind_address, 0)?),
                None,
            ))
        }
    }

    fn effective_ips_for_sockets(&self, udp_sockets: Option<&BoundUdpSockets>) -> Vec<IpAddr> {
        let base_ips = if self.config.candidate_ips.is_empty() {
            detect_default_candidate_ips()
        } else {
            self.config.candidate_ips.clone()
        };
        match udp_sockets {
            Some(socks) => base_ips
                .into_iter()
                .filter(|ip| {
                    (ip.is_ipv4() && socks.v4.is_some()) || (ip.is_ipv6() && socks.v6.is_some())
                })
                .collect(),
            None => base_ips,
        }
    }

    async fn configure_ice_servers(
        &self,
        ice: &mut IceAgent,
        options: Vec<IceServerConfig>,
        post: Vec<IceServerConfig>,
    ) {
        if self.config.transport_policy == IceTransportPolicy::TcpOnly {
            return;
        }
        let mut servers = self.config.ice_servers.clone();
        for server in options.into_iter().chain(post) {
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
        ice.set_ice_servers(resolve_ice_servers(ice.mode(), &servers).await);
    }

    fn build_initial_ice_agent(
        &self,
        now: Instant,
        initial_role: IceRole,
        active_ips: &[IpAddr],
        udp_sockets: Option<&BoundUdpSockets>,
    ) -> IceAgent {
        let mut ice = IceAgent::new(
            now,
            IceAgentConfig {
                mode: IceMode::Full,
                initial_role,
                establish_timeout: self.config.ice_timeout,
                consent_timeout: self.config.ice_timeout.max(Duration::from_secs(15)),
                ..Default::default()
            },
        );

        if let Some(socks) = udp_sockets {
            match self.config.transport_policy {
                IceTransportPolicy::UdpAndTcp | IceTransportPolicy::UdpOnly => {
                    ice.add_local_host_candidates(active_ips, socks.port, None);
                }
                IceTransportPolicy::RelayOnly => {
                    for &ip in active_ips {
                        let tid = if ip.is_ipv4() {
                            TransportId::UdpV4
                        } else {
                            TransportId::UdpV6
                        };
                        ice.add_udp_gather_base(tid, SocketAddr::new(ip, socks.port));
                    }
                }
                IceTransportPolicy::TcpOnly => {}
            }
        }

        ice
    }

    fn build_initial_sdp_candidates(
        &self,
        active_ips: &[IpAddr],
        udp_sockets: Option<&BoundUdpSockets>,
    ) -> Vec<Candidate> {
        match self.config.transport_policy {
            IceTransportPolicy::UdpAndTcp => {
                build_client_local_candidates(active_ips, udp_sockets.map(|s| s.port), true)
            }
            IceTransportPolicy::UdpOnly => {
                build_client_local_candidates(active_ips, udp_sockets.map(|s| s.port), false)
            }
            IceTransportPolicy::TcpOnly => build_client_local_candidates(active_ips, None, true),
            IceTransportPolicy::RelayOnly => Vec::new(),
        }
    }

    fn arm_tcp_fallback_deadline(
        &self,
        engine: &WebRtcClientEngine<Arc<Mutex<T>>>,
        connected_tcp_remotes: &HashSet<SocketAddr>,
    ) -> Option<Instant> {
        if self.config.transport_policy == IceTransportPolicy::UdpAndTcp {
            let remote_addrs = engine.remote_tcp_passive_addrs();
            if remote_addrs
                .iter()
                .any(|addr| !connected_tcp_remotes.contains(addr))
            {
                return Some(Instant::now() + Duration::from_millis(300));
            }
        }
        None
    }

    async fn maybe_connect_tcp_candidates(
        &self,
        engine: &mut WebRtcClientEngine<Arc<Mutex<T>>>,
        tcp_senders: &mut HashMap<u64, mpsc::Sender<Bytes>>,
        connected_remotes: &mut HashSet<SocketAddr>,
        next_conn_id: &mut u64,
        tcp_tx_ev: &mpsc::Sender<TcpInboundEvent>,
        force_tcp: bool,
    ) -> WebRtcClientResult<()> {
        let should_connect_tcp = match self.config.transport_policy {
            IceTransportPolicy::TcpOnly => true,
            IceTransportPolicy::UdpAndTcp => {
                // Connect active TCP immediately if server offered only TCP candidates (no UDP),
                // or on fallback once UDP connectivity checks fail to produce a selected pair.
                force_tcp
                    || !engine
                        .negotiated()
                        .remote_candidates
                        .iter()
                        .any(Candidate::is_udp)
            }
            IceTransportPolicy::UdpOnly | IceTransportPolicy::RelayOnly => false,
        };
        if !should_connect_tcp {
            return Ok(());
        }

        let dial_timeout = if force_tcp {
            self.config.http.connect_timeout.min(Duration::from_secs(2))
        } else {
            self.config.http.connect_timeout
        };
        let remote_addrs = engine.remote_tcp_passive_addrs();
        for remote_addr in remote_addrs {
            if connected_remotes.contains(&remote_addr) {
                continue;
            }
            if let Ok(Ok(stream)) =
                time::timeout(dial_timeout, TcpStream::connect(remote_addr)).await
            {
                let _ = stream.set_nodelay(true);
                let Ok(local_addr) = stream.local_addr() else {
                    continue;
                };
                let conn_id = *next_conn_id;
                *next_conn_id += 1;
                connected_remotes.insert(remote_addr);

                let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(TCP_OUTBOUND_QUEUE_CAP);
                tcp_senders.insert(conn_id, out_tx);
                let ev_tx = tcp_tx_ev.clone();

                tokio::spawn(async move {
                    let mut framed = Framed::new(stream, Rfc4571Framed::default());
                    loop {
                        tokio::select! {
                            inbound = framed.next() => {
                                match inbound {
                                    Some(Ok(frame)) => {
                                        if ev_tx
                                            .send(TcpInboundEvent::Frame {
                                                conn_id,
                                                peer_addr: remote_addr,
                                                data: frame.to_vec(),
                                            })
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
                    let _ = ev_tx.send(TcpInboundEvent::Closed(conn_id)).await;
                });

                engine.register_tcp_active_connection(
                    Instant::now(),
                    conn_id,
                    local_addr,
                    remote_addr,
                )?;
            }
        }

        Ok(())
    }

    fn emit_sdp_tap(&self, kind: &'static str, direction: TapDir, sdp_text: &str) {
        if T::ENABLED
            && let Ok(mut guard) = self.tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Signaling(TapSignalingEvent::Sdp {
                    kind,
                    direction,
                    sdp_text: Arc::from(sdp_text),
                }),
            );
        }
    }

    async fn discover_ice_servers(&self, url: &Url) -> WebRtcClientResult<Vec<IceServerConfig>> {
        let need_preflight = self.config.preflight_options
            || (self.config.transport_policy == IceTransportPolicy::RelayOnly
                && self.config.ice_servers.is_empty());
        if !need_preflight {
            return Ok(Vec::new());
        }

        let (_, head, mut conn) = self
            .http
            .execute_with_tap(
                url,
                HttpMethod::Options,
                Vec::new(),
                Bytes::new(),
                self.tap.clone(),
            )
            .await?;
        let _ = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await;
        if !(200..300).contains(&head.status) {
            return Ok(Vec::new());
        }
        Ok(IceServerConfig::parse_from_link_headers(
            head.header_values("Link"),
        ))
    }

    async fn post_sdp_offer(
        &self,
        url: &Url,
        offer_sdp: Option<&str>,
    ) -> WebRtcClientResult<(ActiveSignalingResource, String, Vec<IceServerConfig>)> {
        let mut headers = vec![("Accept".to_owned(), MIME_APPLICATION_SDP.to_owned())];
        let body = match offer_sdp {
            Some(sdp) => {
                headers.push(("Content-Type".to_owned(), MIME_APPLICATION_SDP.to_owned()));
                Bytes::copy_from_slice(sdp.as_bytes())
            }
            None => Bytes::new(),
        };

        let (effective_url, head, mut conn) = self
            .http
            .execute_with_tap(url, HttpMethod::Post, headers, body, self.tap.clone())
            .await?;
        let resp_bytes = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
        let resp_text = String::from_utf8_lossy(&resp_bytes).into_owned();

        if head.status != 201 && head.status != 200 {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
                reason: head.reason,
                body: resp_text,
            });
        }

        let location = head
            .header("Location")
            .ok_or(WebRtcClientError::MissingLocationHeader)?;
        let resource_url = effective_url.join(location)?;
        let etag = head.header("ETag").map(ToOwned::to_owned);
        let ice_servers = IceServerConfig::parse_from_link_headers(head.header_values("Link"));
        let layer_url = find_link_uri_by_rel(head.header_values("Link"), WHEP_EXT_LAYER_REL)
            .and_then(|u| effective_url.join(&u).ok());

        Ok((
            ActiveSignalingResource {
                resource_url,
                etag,
                layer_url,
            },
            resp_text,
            ice_servers,
        ))
    }

    async fn patch_sdp_answer(
        &self,
        resource: &ActiveSignalingResource,
        answer_sdp: &str,
    ) -> WebRtcClientResult<()> {
        let mut headers = vec![("Content-Type".to_owned(), MIME_APPLICATION_SDP.to_owned())];
        if let Some(ref etag) = resource.etag {
            headers.push(("If-Match".to_owned(), etag.clone()));
        }
        let (_, head, mut conn) = self
            .http
            .execute_with_tap(
                &resource.resource_url,
                HttpMethod::Patch,
                headers,
                Bytes::copy_from_slice(answer_sdp.as_bytes()),
                self.tap.clone(),
            )
            .await?;
        let body = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
        if !(200..300).contains(&head.status) {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
                reason: head.reason,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }
        Ok(())
    }

    async fn send_trickle_sdpfrag(
        &self,
        resource: &ActiveSignalingResource,
        sdpfrag: String,
    ) -> WebRtcClientResult<()> {
        if sdpfrag.is_empty() {
            return Ok(());
        }
        self.emit_sdp_tap("trickle-ice-sdpfrag", TapDir::Tx, &sdpfrag);

        let mut headers = vec![(
            "Content-Type".to_owned(),
            MIME_APPLICATION_TRICKLE_ICE_SDPFRAG.to_owned(),
        )];
        if let Some(ref etag) = resource.etag {
            headers.push(("If-Match".to_owned(), etag.clone()));
        }
        let (_, head, mut conn) = self
            .http
            .execute_with_tap(
                &resource.resource_url,
                HttpMethod::Patch,
                headers,
                Bytes::copy_from_slice(sdpfrag.as_bytes()),
                self.tap.clone(),
            )
            .await?;
        let _ = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await;
        if !(200..300).contains(&head.status) {
            tracing::debug!(
                status = head.status,
                "Trickle ICE PATCH non-2xx response (continuing session)"
            );
        }
        Ok(())
    }

    async fn exchange_ice_restart_http(
        &self,
        resource: &mut ActiveSignalingResource,
        req_body: String,
    ) -> WebRtcClientResult<String> {
        self.emit_sdp_tap("ice-restart-request", TapDir::Tx, &req_body);

        let mut headers = vec![(
            "Content-Type".to_owned(),
            MIME_APPLICATION_TRICKLE_ICE_SDPFRAG.to_owned(),
        )];
        let etag = resource.etag.clone().unwrap_or_else(|| "*".to_owned());
        headers.push(("If-Match".to_owned(), etag));

        let (_, head, mut conn) = self
            .http
            .execute_with_tap(
                &resource.resource_url,
                HttpMethod::Patch,
                headers,
                Bytes::copy_from_slice(req_body.as_bytes()),
                self.tap.clone(),
            )
            .await?;
        let resp_bytes = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
        let resp_body = String::from_utf8_lossy(&resp_bytes).into_owned();

        if !(200..300).contains(&head.status) {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
                reason: head.reason,
                body: resp_body,
            });
        }

        if let Some(new_etag) = head.header("ETag") {
            resource.etag = Some(new_etag.to_owned());
        }
        if !resp_body.trim().is_empty() {
            self.emit_sdp_tap("ice-restart-response", TapDir::Rx, &resp_body);
        }
        Ok(resp_body)
    }

    async fn select_whep_layer(
        &self,
        resource: &ActiveSignalingResource,
        rid: &str,
    ) -> WebRtcClientResult<()> {
        let target_url = match &resource.layer_url {
            Some(u) => u.clone(),
            None => {
                let mut fallback = resource.resource_url.clone();
                let base_path = fallback.path().trim_end_matches('/').to_owned();
                fallback.set_path(&format!("{base_path}/layer"));
                fallback
            }
        };

        let is_auto = rid.trim().is_empty() || rid.eq_ignore_ascii_case("auto");
        let (method, headers, body) = if is_auto {
            (HttpMethod::Delete, Vec::new(), Bytes::new())
        } else {
            let payload = json!({ "encodingId": rid }).to_string();
            (
                HttpMethod::Post,
                vec![("Content-Type".to_owned(), MIME_APPLICATION_JSON.to_owned())],
                Bytes::from(payload),
            )
        };

        let (_, head, mut conn) = self
            .http
            .execute_with_tap(&target_url, method, headers, body, self.tap.clone())
            .await?;
        let resp_body = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
        if !(200..300).contains(&head.status) {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
                reason: head.reason,
                body: String::from_utf8_lossy(&resp_body).into_owned(),
            });
        }
        Ok(())
    }

    async fn delete_resource(&self, resource: &ActiveSignalingResource) -> WebRtcClientResult<()> {
        let (_, _head, mut conn) = self
            .http
            .execute_with_tap(
                &resource.resource_url,
                HttpMethod::Delete,
                Vec::new(),
                Bytes::new(),
                self.tap.clone(),
            )
            .await?;
        let _ = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await;
        Ok(())
    }
}

fn build_trickle_sdpfrag<T: WireTap>(
    engine: &WebRtcClientEngine<T>,
    candidates: Vec<Candidate>,
) -> String {
    if candidates.is_empty() {
        return String::new();
    }
    let mid = engine
        .negotiated()
        .video
        .as_ref()
        .map(|v| v.mid.clone())
        .or_else(|| engine.negotiated().audio.as_ref().map(|a| a.mid.clone()))
        .unwrap_or_else(|| "0".to_owned());
    TrickleIceSdpFrag {
        ice_ufrag: Some(engine.ice().local_ufrag().to_owned()),
        ice_pwd: Some(engine.ice().local_pwd().to_owned()),
        mid: Some(mid),
        candidates,
        end_of_candidates: false,
    }
    .to_sdpfrag_string()
}

fn spawn_control_adapter(mut rx: mpsc::Receiver<ClientControl>) -> mpsc::Receiver<WebRtcControl> {
    let (tx, out_rx) = mpsc::channel(16);
    tokio::spawn(async move {
        while let Some(c) = rx.recv().await {
            if tx.send(WebRtcControl::Client(c)).await.is_err() {
                break;
            }
        }
    });
    out_rx
}

fn record_probed_whip_frame(
    frame: &MediaFrame,
    video_codec: &mut Option<RtpVideoCodec>,
    audio_codec: &mut Option<RtpAudioCodec>,
    discovered_rids: &mut Vec<String>,
) -> bool {
    match frame {
        MediaFrame::Metadata { metadata, .. } => {
            if video_codec.is_none()
                && let Some(vc) = metadata.video_codec
            {
                *video_codec = RtpVideoCodec::try_from(vc).ok();
            }
            if audio_codec.is_none()
                && let Some(ac) = metadata.audio_codec
            {
                *audio_codec = RtpAudioCodec::try_from(ac)
                    .ok()
                    .filter(|&c| c == RtpAudioCodec::Opus);
            }
            false
        }
        MediaFrame::VideoConfig { config, .. } => {
            if video_codec.is_none() {
                *video_codec = RtpVideoCodec::try_from(
                    codec_common::video::VideoCodecCommon::from(config.as_ref()),
                )
                .ok();
            }
            if let Some(rid) = frame.video_layer()
                && !discovered_rids.iter().any(|r| r == rid)
            {
                discovered_rids.push(rid.to_owned());
            }
            false
        }
        MediaFrame::AudioConfig { config, .. } => {
            if audio_codec.is_none() {
                *audio_codec = RtpAudioCodec::try_from(
                    codec_common::audio::AudioCodecCommon::from(config.as_ref()),
                )
                .ok()
                .filter(|&c| c == RtpAudioCodec::Opus);
            }
            false
        }
        MediaFrame::Video { frame_info, .. } => {
            if video_codec.is_none() {
                *video_codec = RtpVideoCodec::try_from(frame_info.codec_id).ok();
            }
            if let Some(rid) = frame.video_layer()
                && !discovered_rids.iter().any(|r| r == rid)
            {
                discovered_rids.push(rid.to_owned());
            }
            true
        }
        MediaFrame::Audio { frame_info, .. } => {
            if audio_codec.is_none() {
                *audio_codec = RtpAudioCodec::try_from(frame_info.codec_id)
                    .ok()
                    .filter(|&c| c == RtpAudioCodec::Opus);
            }
            true
        }
    }
}

async fn probe_initial_whip_frames(
    frame_rx: &mut mpsc::Receiver<MediaFrame>,
) -> WebRtcClientResult<(WhipPublishSpec, Vec<MediaFrame>)> {
    let mut buffered = Vec::new();
    let mut video_codec: Option<RtpVideoCodec> = None;
    let mut audio_codec: Option<RtpAudioCodec> = None;
    let mut discovered_rids: Vec<String> = Vec::new();

    while let Some(frame) = frame_rx.recv().await {
        let is_payload = record_probed_whip_frame(
            &frame,
            &mut video_codec,
            &mut audio_codec,
            &mut discovered_rids,
        );
        buffered.push(frame);
        if is_payload || (video_codec.is_some() && audio_codec.is_some()) {
            break;
        }
    }

    // Drain any immediately queued frames in the channel (e.g. companion Simulcast layers or Opus config).
    while let Ok(frame) = frame_rx.try_recv() {
        record_probed_whip_frame(
            &frame,
            &mut video_codec,
            &mut audio_codec,
            &mut discovered_rids,
        );
        buffered.push(frame);
    }

    // If only one media type has appeared so far (e.g. audio-only Opus stream or staggered A/V startup),
    // wait up to 40ms for a companion track before negotiating an audio-only or video-only WHIP Offer.
    if (video_codec.is_some()) ^ (audio_codec.is_some()) {
        let deadline = time::Instant::now() + Duration::from_millis(40);
        while video_codec.is_none() || audio_codec.is_none() {
            match time::timeout_at(deadline, frame_rx.recv()).await {
                Ok(Some(frame)) => {
                    record_probed_whip_frame(
                        &frame,
                        &mut video_codec,
                        &mut audio_codec,
                        &mut discovered_rids,
                    );
                    buffered.push(frame);
                }
                _ => break,
            }
        }
    }

    if video_codec.is_none() && audio_codec.is_none() {
        return Err(WebRtcClientError::NoSupportedMediaTracks);
    }

    let simulcast_layers = if discovered_rids.len() >= 2 {
        discovered_rids
            .into_iter()
            .enumerate()
            .map(|(idx, rid)| {
                let base_ssrc = 0x2000_0000u32 + (idx as u32) * 10;
                WhipSimulcastLayerSpec::new(rid, base_ssrc, Some(base_ssrc + 1))
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok((
        WhipPublishSpec {
            stream_id: None,
            video_codec,
            video_fmtp: None,
            simulcast_layers,
            audio_codec,
            keyframe_request_tx: None,
        },
        buffered,
    ))
}

async fn drain_transmits<T: WireTap>(
    engine: &mut WebRtcClientEngine<T>,
    udp_sockets: Option<&BoundUdpSockets>,
    tcp_senders: &HashMap<u64, mpsc::Sender<Bytes>>,
) {
    while let Some(ClientTransmit {
        transport_id,
        dst,
        is_media,
        bytes,
    }) = engine.pop_transmit()
    {
        match transport_id {
            TransportId::UdpV4 | TransportId::UdpV6 | TransportId::TurnRelay(_) => {
                if let Some(sock) = udp_sockets.and_then(|s| s.socket_for(dst)) {
                    let _ = sock.send_to(&bytes, dst).await;
                }
            }
            TransportId::Tcp(conn_id) => {
                if let Some(tx) = tcp_senders.get(&conn_id) {
                    if is_media {
                        let _ = tx.try_send(bytes);
                    } else {
                        let _ = tx.send(bytes).await;
                    }
                }
            }
        }
    }
}

async fn drain_whep_events<S: MediaSink, T: WireTap>(
    engine: &mut WebRtcClientEngine<T>,
    sink: &mut S,
    pending_trickle: &mut Vec<Candidate>,
) -> WebRtcClientResult<bool> {
    while let Some(ev) = engine.pop_event() {
        match ev {
            WebRtcClientEvent::TrickleLocalCandidate(cand) => {
                pending_trickle.push(cand);
            }
            WebRtcClientEvent::MediaFrame(seq_frame) => {
                if sink.send_frame(*seq_frame).await.is_err() {
                    return Ok(false);
                }
            }
            WebRtcClientEvent::MediaEstablished | WebRtcClientEvent::KeyframeRequested { .. } => {}
            WebRtcClientEvent::Closed(_) => return Ok(false),
        }
    }
    Ok(true)
}

fn drain_whip_events<T: WireTap>(
    engine: &mut WebRtcClientEngine<T>,
    pending_trickle: &mut Vec<Candidate>,
    kf_tx: Option<&mpsc::UnboundedSender<Option<String>>>,
) {
    while let Some(ev) = engine.pop_event() {
        match ev {
            WebRtcClientEvent::TrickleLocalCandidate(cand) => {
                pending_trickle.push(cand);
            }
            WebRtcClientEvent::KeyframeRequested { rid, .. } => {
                if let Some(tx) = kf_tx {
                    let _ = tx.send(rid);
                }
            }
            WebRtcClientEvent::MediaEstablished
            | WebRtcClientEvent::MediaFrame(_)
            | WebRtcClientEvent::Closed(_) => {}
        }
    }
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

async fn recv_control_opt(rx: Option<&mut mpsc::Receiver<WebRtcControl>>) -> Option<WebRtcControl> {
    match rx {
        Some(r) => r.recv().await,
        None => pending().await,
    }
}

async fn recv_frame_when_ready(
    rx: &mut mpsc::Receiver<MediaFrame>,
    ready: bool,
) -> Option<MediaFrame> {
    if ready {
        rx.recv().await
    } else {
        pending().await
    }
}

fn merge_deadlines(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => time::sleep_until(time::Instant::from_std(t)).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gathering_combines_configuration_and_both_discovery_responses() {
        let client = WebRtcClient::new(WebRtcClientConfig {
            ice_servers: vec![IceServerConfig::stun("stun:127.0.0.1:3478")],
            ..Default::default()
        });
        let options = IceServerConfig::parse_from_link_headers([
            r#"<stun:127.0.0.1:3479>; rel="ice-server""#,
        ]);
        let post = IceServerConfig::parse_from_link_headers([
            r#"<stun:127.0.0.1:3479>; rel="ice-server", <turn:127.0.0.1:3480>; rel="ice-server"; username="alice"; credential="example""#,
        ]);
        let now = Instant::now();
        let mut ice = IceAgent::new(
            now,
            IceAgentConfig {
                mode: IceMode::Full,
                ..Default::default()
            },
        );
        ice.add_local_host_candidates(&[IpAddr::from([127, 0, 0, 1])], 5000, None);
        client.configure_ice_servers(&mut ice, options, post).await;
        assert!(ice.has_turn_servers());
        let sent = ice.start_gathering(now).transmits;
        assert_eq!(
            sent.iter().map(|tx| tx.dst.port()).collect::<Vec<_>>(),
            [3478, 3479, 3480]
        );
    }
}
