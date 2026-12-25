//! RIST UDP listener (`Simple` dual-port RTP+RTCP or `Main` single-port GRE) backed by `StreamCenter`.

use std::{net::SocketAddr, sync::Arc, time::Instant};

use bytes::{Bytes, BytesMut};
use mpegts_adapter::{MpegTsDemuxConfig, MpegTsMuxConfig, MpegTsMuxer, MpegTsStreamDemuxEngine};
use observability::ObservabilityHub;
use rist_proto::{RistAction, RistProfile, RistSessionConfig, RistSessionEngine};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthProtocol, PlayIntent, PublishIntent, RequestMeta,
    authorize,
};
use stream_center::{
    events::{PublishRequest, SubscribeRequest},
    stream_center::StreamCenterHandle,
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{EndpointInfo, PlaybackOptions, StreamIdentifier};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::{RistServerConfig, RistServerMode},
    errors::{RistServerError, RistServerResult},
    obs::RistSessionObs,
};

const MAX_TS_CHUNK: usize = 7 * 188;

fn profile_label(profile: RistProfile) -> &'static str {
    match profile {
        RistProfile::Simple => "simple",
        RistProfile::Main => "main",
    }
}

async fn bind_simple_pair(
    ip: std::net::IpAddr,
    port: u16,
) -> std::io::Result<(UdpSocket, UdpSocket)> {
    if port != 0 {
        let rtp = UdpSocket::bind(SocketAddr::new(ip, port)).await?;
        let rtcp = UdpSocket::bind(SocketAddr::new(ip, port.saturating_add(1))).await?;
        return Ok((rtp, rtcp));
    }
    let mut last_err = None;
    for _ in 0..16 {
        let rtp = UdpSocket::bind(SocketAddr::new(ip, 0)).await?;
        let p = rtp.local_addr()?.port();
        if p == u16::MAX {
            continue;
        }
        match UdpSocket::bind(SocketAddr::new(ip, p + 1)).await {
            Ok(rtcp) => return Ok((rtp, rtcp)),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "failed to bind RTP/RTCP pair",
        )
    }))
}

pub struct PreparedRistServer {
    config: RistServerConfig,
    rtp_or_gre: Arc<UdpSocket>,
    rtcp: Option<Arc<UdpSocket>>,
    local_addr: SocketAddr,
    rtcp_local_addr: Option<SocketAddr>,
    center: StreamCenterHandle,
    admission: AdmissionService,
    obs_hub: Option<ObservabilityHub>,
}

impl PreparedRistServer {
    pub async fn bind(
        config: RistServerConfig,
        center: StreamCenterHandle,
        admission: AdmissionService,
        obs_hub: Option<ObservabilityHub>,
    ) -> RistServerResult<Self> {
        config.validate()?;
        admission.check_listener(config.address)?;
        let (rtp_or_gre, rtcp) = match config.profile {
            RistProfile::Main => {
                let s = UdpSocket::bind(SocketAddr::new(config.address, config.port)).await?;
                (Arc::new(s), None)
            }
            RistProfile::Simple => {
                let (rtp, rtcp) = bind_simple_pair(config.address, config.port).await?;
                (Arc::new(rtp), Some(Arc::new(rtcp)))
            }
        };
        let local_addr = rtp_or_gre.local_addr()?;
        let rtcp_local_addr = rtcp.as_ref().and_then(|s| s.local_addr().ok());
        Ok(Self {
            config,
            rtp_or_gre,
            rtcp,
            local_addr,
            rtcp_local_addr,
            center,
            admission,
            obs_hub,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn rtcp_local_addr(&self) -> Option<SocketAddr> {
        self.rtcp_local_addr
    }

    pub fn bound_port(&self) -> u16 {
        self.local_addr.port()
    }

    pub async fn run_until(self, cancel: CancellationToken) -> RistServerResult<()> {
        let stream_id = StreamIdentifier::new(self.config.app.clone(), self.config.stream.clone())
            .map_err(|_| RistServerError::InvalidConfig("invalid app or stream identifier"))?;
        match self.config.mode {
            RistServerMode::Ingest => self.run_ingest(stream_id, cancel).await,
            RistServerMode::Egress => self.run_egress(stream_id, cancel).await,
        }
    }

    async fn exec_actions(
        rtp_or_gre: &UdpSocket,
        rtcp: Option<&UdpSocket>,
        peer_rtp_or_gre: Option<SocketAddr>,
        peer_rtcp: Option<SocketAddr>,
        actions: Vec<RistAction>,
        obs: &RistSessionObs,
        ts_out: &mut Vec<Bytes>,
    ) -> bool {
        let mut closed = false;
        for act in actions {
            match act {
                RistAction::SendGre(b) | RistAction::SendRtp(b) => {
                    if let Some(peer) = peer_rtp_or_gre
                        && rtp_or_gre.send_to(&b, peer).await.is_ok()
                    {
                        obs.record_tx();
                    }
                }
                RistAction::SendRtcp(b) => {
                    let target = peer_rtcp.or_else(|| {
                        peer_rtp_or_gre.map(|a| SocketAddr::new(a.ip(), a.port().saturating_add(1)))
                    });
                    if let (Some(sock), Some(peer)) = (rtcp, target)
                        && sock.send_to(&b, peer).await.is_ok()
                    {
                        obs.record_tx();
                    }
                }
                RistAction::DeliverTs(ts) => ts_out.push(ts),
                RistAction::Closed => closed = true,
            }
        }
        closed
    }

    async fn run_ingest(
        self,
        stream_id: StreamIdentifier,
        cancel: CancellationToken,
    ) -> RistServerResult<()> {
        let mut cfg = RistSessionConfig::new(self.config.profile, 0x5249_5354);
        cfg.virt_dst_port = self.config.virt_dst_port;
        cfg.buffer_ms = self.config.buffer_ms;
        cfg.idle_timeout = self.config.idle_timeout;

        let mut buf_rtp = vec![0u8; 2048];
        let mut buf_rtcp = vec![0u8; 2048];
        let mut ts_out = Vec::new();
        let mut frames = Vec::new();

        'outer: while !cancel.is_cancelled() {
            // Wait for first packet to identify and authorize the ingest peer.
            let (first_bytes, peer_addr, is_rtcp) = tokio::select! {
                _ = cancel.cancelled() => break 'outer,
                r = self.rtp_or_gre.recv_from(&mut buf_rtp) => {
                    let Ok((n, peer)) = r else { continue; };
                    (Bytes::copy_from_slice(&buf_rtp[..n]), peer, false)
                }
                r = async {
                    match &self.rtcp {
                        Some(s) => s.recv_from(&mut buf_rtcp).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Ok((n, peer)) = r else { continue; };
                    (Bytes::copy_from_slice(&buf_rtcp[..n]), peer, true)
                }
            };
            if is_rtcp {
                continue;
            }

            let session_id = Uuid::now_v7().to_string();
            let meta = RequestMeta::new(
                AuthProtocol::Rist,
                Some(peer_addr),
                Some(session_id.clone()),
            );
            let auth = match authorize(
                &self.admission,
                meta,
                PublishIntent {
                    stream: stream_id.clone(),
                },
                &AuthCredential::None,
            )
            .await
            {
                Ok(a) => a,
                Err(_) => {
                    tracing::warn!(operation = "rist.ingest_auth_denied", peer = %peer_addr);
                    continue;
                }
            };
            let (_, intent, grant) = auth.into_parts();
            let mut pub_req = PublishRequest::new(PublishProtocol::RIST, intent.stream);
            pub_req.endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_addr));
            let publication = self.center.publish(pub_req).await?;
            let obs = RistSessionObs::register(
                self.obs_hub.as_ref(),
                &session_id,
                peer_addr,
                profile_label(self.config.profile),
                "publish",
            );
            let now = Instant::now();
            let mut engine = RistSessionEngine::new(cfg.clone(), 1, now);
            let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
            let mut peer_rtcp = (self.config.profile == RistProfile::Simple)
                .then(|| SocketAddr::new(peer_addr.ip(), peer_addr.port().saturating_add(1)));

            obs.record_rx();
            let first_acts = match self.config.profile {
                RistProfile::Main => engine.on_gre_datagram(first_bytes, now),
                RistProfile::Simple => engine.on_rtp_datagram(first_bytes, now),
            };
            if let Ok(acts) = first_acts {
                let _ = Self::exec_actions(
                    &self.rtp_or_gre,
                    self.rtcp.as_deref(),
                    Some(peer_addr),
                    peer_rtcp,
                    acts,
                    &obs,
                    &mut ts_out,
                )
                .await;
            }

            let mut closed = false;
            while !closed {
                for ts in ts_out.drain(..) {
                    if demux.push_bytes(&ts, &mut frames).is_err() {
                        closed = true;
                        break;
                    }
                    for frame in frames.drain(..) {
                        if matches!(
                            publication.try_send(frame),
                            Err(stream_center::events::PublishError::Closed(_))
                        ) {
                            closed = true;
                            break;
                        }
                    }
                }
                if closed {
                    break;
                }
                obs.sync_engine_counters(engine.rexmit_packets, engine.repaired_packets);
                let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = grant.expired() => break,
                    r = self.rtp_or_gre.recv_from(&mut buf_rtp) => {
                        let Ok((n, from)) = r else { continue; };
                        if from != peer_addr {
                            continue;
                        }
                        obs.record_rx();
                        let now = Instant::now();
                        let b = Bytes::copy_from_slice(&buf_rtp[..n]);
                        let acts = match self.config.profile {
                            RistProfile::Main => engine.on_gre_datagram(b, now),
                            RistProfile::Simple => engine.on_rtp_datagram(b, now),
                        };
                        if let Ok(acts) = acts {
                            closed = Self::exec_actions(
                                &self.rtp_or_gre,
                                self.rtcp.as_deref(),
                                Some(peer_addr),
                                peer_rtcp,
                                acts,
                                &obs,
                                &mut ts_out,
                            ).await;
                        }
                    }
                    r = async {
                        match &self.rtcp {
                            Some(s) => s.recv_from(&mut buf_rtcp).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let Ok((n, from)) = r else { continue; };
                        peer_rtcp = Some(from);
                        obs.record_rx();
                        let b = Bytes::copy_from_slice(&buf_rtcp[..n]);
                        if let Ok(acts) = engine.on_rtcp_datagram(b, Instant::now()) {
                            closed = Self::exec_actions(
                                &self.rtp_or_gre,
                                self.rtcp.as_deref(),
                                Some(peer_addr),
                                peer_rtcp,
                                acts,
                                &obs,
                                &mut ts_out,
                            ).await;
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        if let Ok(acts) = engine.poll(Instant::now()) {
                            closed = Self::exec_actions(
                                &self.rtp_or_gre,
                                self.rtcp.as_deref(),
                                Some(peer_addr),
                                peer_rtcp,
                                acts,
                                &obs,
                                &mut ts_out,
                            ).await;
                        }
                    }
                }
            }
            let _ = publication.close().await;
        }
        Ok(())
    }

    async fn run_egress(
        self,
        stream_id: StreamIdentifier,
        cancel: CancellationToken,
    ) -> RistServerResult<()> {
        let mut cfg = RistSessionConfig::new(self.config.profile, 0x5249_5356);
        cfg.virt_dst_port = self.config.virt_dst_port;
        cfg.buffer_ms = self.config.buffer_ms;
        cfg.idle_timeout = self.config.idle_timeout;

        let mut buf_rtp = vec![0u8; 2048];
        let mut buf_rtcp = vec![0u8; 2048];
        let mut ts_out = Vec::new();
        let mut ts_buf = BytesMut::new();

        'outer: while !cancel.is_cancelled() {
            let (first_bytes, from_addr, from_rtcp) = tokio::select! {
                _ = cancel.cancelled() => break 'outer,
                r = self.rtp_or_gre.recv_from(&mut buf_rtp) => {
                    let Ok((n, peer)) = r else { continue; };
                    (Bytes::copy_from_slice(&buf_rtp[..n]), peer, false)
                }
                r = async {
                    match &self.rtcp {
                        Some(s) => s.recv_from(&mut buf_rtcp).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Ok((n, peer)) = r else { continue; };
                    (Bytes::copy_from_slice(&buf_rtcp[..n]), peer, true)
                }
            };
            let peer_rtp = if from_rtcp {
                SocketAddr::new(from_addr.ip(), from_addr.port().saturating_sub(1))
            } else {
                from_addr
            };
            let peer_rtcp = if from_rtcp {
                Some(from_addr)
            } else {
                (self.config.profile == RistProfile::Simple)
                    .then(|| SocketAddr::new(from_addr.ip(), from_addr.port().saturating_add(1)))
            };

            let session_id = Uuid::now_v7().to_string();
            let meta =
                RequestMeta::new(AuthProtocol::Rist, Some(peer_rtp), Some(session_id.clone()));
            let auth = match authorize(
                &self.admission,
                meta,
                PlayIntent {
                    stream: stream_id.clone(),
                    options: PlaybackOptions::default(),
                },
                &AuthCredential::None,
            )
            .await
            {
                Ok(a) => a,
                Err(_) => {
                    tracing::warn!(operation = "rist.egress_auth_denied", peer = %peer_rtp);
                    continue;
                }
            };
            let (_, intent, grant) = auth.into_parts();
            let mut sub_req =
                SubscribeRequest::current(PlayProtocol::RIST, intent.stream, intent.options);
            sub_req.endpoint = EndpointInfo::new(Some(session_id.clone()), Some(peer_rtp));
            let mut sub = match self.center.subscribe(sub_req).await {
                Ok(s) => s,
                Err(_) => continue,
            };
            let obs = RistSessionObs::register(
                self.obs_hub.as_ref(),
                &session_id,
                peer_rtp,
                profile_label(self.config.profile),
                "play",
            );
            let now = Instant::now();
            let mut engine = RistSessionEngine::new(cfg.clone(), 1, now);
            let mut muxer = MpegTsMuxer::new(MpegTsMuxConfig::default())?;
            let rtp_origin = Instant::now();

            // Feed initial keepalive/RTCP packet into engine.
            if from_rtcp {
                let _ = engine.on_rtcp_datagram(first_bytes, now);
            } else if self.config.profile == RistProfile::Main {
                let _ = engine.on_gre_datagram(first_bytes, now);
            }

            let mut closed = false;
            while !closed {
                obs.sync_engine_counters(engine.rexmit_packets, engine.repaired_packets);
                let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = grant.expired() => break,
                    frame_res = sub.recv() => {
                        match frame_res {
                            Ok(Some(frame)) => {
                                if muxer.push_frame(&frame, &mut ts_buf).is_err() {
                                    continue;
                                }
                                let rtp_ts = (rtp_origin.elapsed().as_micros() as u64 * 90 / 1000) as u32;
                                let now = Instant::now();
                                while !ts_buf.is_empty() {
                                    let take = ts_buf.len().min(MAX_TS_CHUNK);
                                    let chunk = ts_buf.split_to(take).freeze();
                                    if let Ok(acts) = engine.send_ts_payload(chunk, rtp_ts, now) {
                                        closed = Self::exec_actions(
                                            &self.rtp_or_gre,
                                            self.rtcp.as_deref(),
                                            Some(peer_rtp),
                                            peer_rtcp,
                                            acts,
                                            &obs,
                                            &mut ts_out,
                                        ).await;
                                    }
                                }
                            }
                            _ => closed = true,
                        }
                    }
                    r = self.rtp_or_gre.recv_from(&mut buf_rtp) => {
                        let Ok((n, from)) = r else { continue; };
                        if from.ip() != peer_rtp.ip() {
                            continue;
                        }
                        obs.record_rx();
                        if self.config.profile == RistProfile::Main {
                            let b = Bytes::copy_from_slice(&buf_rtp[..n]);
                            if let Ok(acts) = engine.on_gre_datagram(b, Instant::now()) {
                                closed = Self::exec_actions(
                                    &self.rtp_or_gre,
                                    self.rtcp.as_deref(),
                                    Some(peer_rtp),
                                    peer_rtcp,
                                    acts,
                                    &obs,
                                    &mut ts_out,
                                ).await;
                            }
                        }
                    }
                    r = async {
                        match &self.rtcp {
                            Some(s) => s.recv_from(&mut buf_rtcp).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let Ok((n, from)) = r else { continue; };
                        obs.record_rx();
                        let b = Bytes::copy_from_slice(&buf_rtcp[..n]);
                        if let Ok(acts) = engine.on_rtcp_datagram(b, Instant::now()) {
                            closed = Self::exec_actions(
                                &self.rtp_or_gre,
                                self.rtcp.as_deref(),
                                Some(peer_rtp),
                                Some(from),
                                acts,
                                &obs,
                                &mut ts_out,
                            ).await;
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        if let Ok(acts) = engine.poll(Instant::now()) {
                            closed = Self::exec_actions(
                                &self.rtp_or_gre,
                                self.rtcp.as_deref(),
                                Some(peer_rtp),
                                peer_rtcp,
                                acts,
                                &obs,
                                &mut ts_out,
                            ).await;
                        }
                    }
                }
                ts_out.clear();
            }
            let _ = sub.close().await;
        }
        Ok(())
    }
}
