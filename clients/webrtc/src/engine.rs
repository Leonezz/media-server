//! Pure Sans-I/O WebRTC client media & transport state machine (`WebRtcClientEngine`).
//!
//! Composes `webrtc_proto::{IceAgent, DtlsSession, SrtpContextPair, demux_packet}`,
//! `rtp_session::{RtpMuxedEngine, TwccReceiver, ClockAnchor}`, and
//! `rtp_adapter::engine::{RtpIngestTrackEngine, RtpEgressTrackEngine}` with zero sockets,
//! zero spawned tasks, zero wall-clock syscalls, and zero-cost [`WireTap`] telemetry.

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant, SystemTime},
};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{
        NoopTap, RtpWireTransport, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent, TapSequencer,
        TapTransportKind, TapUnitId, WireTap,
    },
};
use codec_common::video::VideoCodecCommon;
use rtp_adapter::engine::{RtpEgressTrackEngine, RtpIngestOutput, RtpIngestTrackEngine};
use rtp_formats::{
    header::{
        RtpHeaderExtension, RtpHeaderExtensionEntry, decode_transport_wide_cc,
        encode_abs_send_time, encode_transport_wide_cc,
    },
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{
    clock::ClockAnchor,
    mux::{InboundRtxResult, MuxedPacketOutput, RtpFeedbackEvent, RtpMuxedEngine, is_rtcp_packet},
    twcc::TwccReceiver,
};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    session::SDPMediaType,
};
use smallvec::{SmallVec, smallvec};
use stream_center::gop::MediaFrame;
use tokio_util::bytes::Bytes;
use webrtc_formats::sdp_extension::{
    rfc8122::SetupRole, rfc8445::Candidate, rfc8840::TrickleIceSdpFrag,
};
use webrtc_proto::{
    cert::WebRtcCertificate,
    demux::{DemuxKind, demux_packet},
    dtls::{DtlsPollResult, DtlsSession},
    ice::{IceAgent, IceEvent, IcePoll, SelectedPair},
    negotiate::{ClientNegotiatedSession, NegotiatedRtx, SessionRole},
    srtp::{SrtpContextPair, srtp_profile_name},
    transport::TransportId,
};
use wire_codec::WireEncode;

use crate::errors::{WebRtcClientError, WebRtcClientResult};

const DEFAULT_CLIENT_MTU: usize = 1200;
const MAINTENANCE_INTERVAL: Duration = Duration::from_millis(50);
const RTCP_REPORT_INTERVAL: Duration = Duration::from_secs(1);
const LINEAGE_RING_CAPACITY: usize = 64;

/// Outgoing datagram or RFC 4571 TCP frame produced by [`WebRtcClientEngine`].
#[derive(Debug, Clone)]
pub struct ClientTransmit {
    pub transport_id: TransportId,
    pub dst: SocketAddr,
    pub is_media: bool,
    pub bytes: Bytes,
}

/// High-level protocol & media events emitted by [`WebRtcClientEngine`].
#[derive(Debug)]
pub enum WebRtcClientEvent {
    /// Local candidate gathered asynchronously (STUN `srflx`, TURN `relay`, or active `ICE-TCP`)
    /// ready to be sent via Trickle ICE `PATCH application/trickle-ice-sdpfrag`.
    TrickleLocalCandidate(Candidate),
    /// DTLS-SRTP handshake completed and peer certificate SHA-256 fingerprint verified.
    MediaEstablished,
    /// Depacketized & timestamp-sequenced `MediaFrame` received on a WHEP session.
    MediaFrame(Box<SequencedMediaFrame>),
    /// Upstream server requested an immediate video keyframe (`PLI` or `FIR`) on a WHIP session.
    KeyframeRequested {
        media_ssrc: u32,
        rid: Option<String>,
    },
    /// Session closed with static diagnostic reason.
    Closed(&'static str),
}

struct LineageBucket {
    rtp_ts: u32,
    units: SmallVec<[TapUnitId; 4]>,
    missing_fragments: u16,
}

#[derive(Default)]
struct TrackLineageRing {
    last_seq: Option<u16>,
    pending_gap_count: u16,
    buckets: VecDeque<LineageBucket>,
}

impl TrackLineageRing {
    fn record_primary_packet(
        &mut self,
        track_key: u64,
        seq: u16,
        rtp_ts: u32,
        unit_id: TapUnitId,
        now: Instant,
        tap: &mut impl WireTap,
    ) {
        if let Some(prev) = self.last_seq {
            let expected = prev.wrapping_add(1);
            let diff = seq.wrapping_sub(expected);
            if diff > 0 && diff < 0x8000 {
                self.pending_gap_count = self.pending_gap_count.saturating_add(diff);
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::SequenceGap {
                        track_key,
                        expected_seq: u64::from(expected),
                        actual_seq: u64::from(seq),
                    }),
                );
            }
        }
        self.last_seq = Some(seq);
        self.insert_unit(rtp_ts, unit_id, self.pending_gap_count);
        self.pending_gap_count = 0;
    }

    fn record_rtx_repaired_unit(&mut self, rtp_ts: u32, unit_id: TapUnitId) {
        if let Some(bucket) = self.buckets.iter_mut().rev().find(|b| b.rtp_ts == rtp_ts) {
            bucket.units.push(unit_id);
            bucket.missing_fragments = bucket.missing_fragments.saturating_sub(1);
            return;
        }
        self.insert_unit(rtp_ts, unit_id, 0);
    }

    fn insert_unit(&mut self, rtp_ts: u32, unit_id: TapUnitId, gap_delta: u16) {
        if let Some(bucket) = self.buckets.iter_mut().rev().find(|b| b.rtp_ts == rtp_ts) {
            bucket.units.push(unit_id);
            bucket.missing_fragments = bucket.missing_fragments.saturating_add(gap_delta);
            return;
        }
        if self.buckets.len() >= LINEAGE_RING_CAPACITY {
            self.buckets.pop_front();
        }
        let mut units = SmallVec::new();
        units.push(unit_id);
        self.buckets.push_back(LineageBucket {
            rtp_ts,
            units,
            missing_fragments: gap_delta,
        });
    }

    fn take_for_rtp_ts(&mut self, rtp_ts: Option<u32>) -> (SmallVec<[TapUnitId; 4]>, u16) {
        let Some(target_ts) = rtp_ts else {
            return (SmallVec::new(), 0);
        };
        if let Some(pos) = self.buckets.iter().position(|b| b.rtp_ts == target_ts) {
            let bucket = self.buckets.remove(pos).expect("checked Some");
            return (bucket.units, bucket.missing_fragments);
        }
        (SmallVec::new(), 0)
    }
}

struct WhipEgressLayerState {
    rid: Option<String>,
    ssrc: u32,
    rtx: Option<NegotiatedRtx>,
    egress: RtpEgressTrackEngine,
    last_ts_ms: Option<u64>,
}

/// Pure Sans-I/O WebRTC client session engine (WHIP publish or WHEP play).
pub struct WebRtcClientEngine<T: WireTap = NoopTap> {
    ice: IceAgent,
    cert: WebRtcCertificate,
    dtls: DtlsSession,
    dtls_fingerprint_verified: bool,
    srtp: Option<SrtpContextPair>,
    negotiated: ClientNegotiatedSession,
    selected_pair: Option<SelectedPair>,
    clock_anchor: ClockAnchor,
    mux_engine: RtpMuxedEngine,
    twcc_receiver: TwccReceiver,
    outbound_twcc_seq: u16,
    mtu: usize,
    initial_pli_sent: bool,
    closed: bool,
    next_maintenance_at: Option<Instant>,
    next_rtcp_report_at: Option<Instant>,

    // WHEP Play (`a=recvonly`)
    video_ingest: Option<RtpIngestTrackEngine>,
    audio_ingest: Option<RtpIngestTrackEngine>,
    remote_video_ssrc: Option<u32>,
    remote_audio_ssrc: Option<u32>,
    video_lineage_ring: TrackLineageRing,
    audio_lineage_ring: TrackLineageRing,

    // WHIP Publish (`a=sendonly`)
    whip_video_layers: Vec<WhipEgressLayerState>,
    audio_egress: Option<RtpEgressTrackEngine>,

    tap: T,
    tap_seq: TapSequencer,
    transmits: VecDeque<ClientTransmit>,
    events: VecDeque<WebRtcClientEvent>,
}

impl<T: WireTap> WebRtcClientEngine<T> {
    /// Construct a new Sans-I/O client media engine after SDP negotiation completes.
    pub fn new(
        now: Instant,
        clock_anchor: ClockAnchor,
        mut ice: IceAgent,
        cert: WebRtcCertificate,
        negotiated: ClientNegotiatedSession,
        mtu: usize,
        tap: T,
    ) -> WebRtcClientResult<Self> {
        let mtu = if mtu == 0 {
            DEFAULT_CLIENT_MTU
        } else {
            mtu.max(256)
        };
        let dtls = match negotiated.dtls_setup {
            SetupRole::Passive => DtlsSession::new_server(cert.dtls_cert.clone(), now)?,
            _ => DtlsSession::new_client(cert.dtls_cert.clone(), now)?,
        };

        let mut mux_engine = RtpMuxedEngine::with_clock_anchor(clock_anchor);
        let cname = format!("yams-cli-{}", ice.local_ufrag());

        let mut video_ingest = None;
        let mut audio_ingest = None;
        let mut remote_video_ssrc = None;
        let mut remote_audio_ssrc = None;
        let mut whip_video_layers = Vec::new();
        let mut audio_egress = None;

        match negotiated.role {
            SessionRole::WhepPlay => {
                if let Some(ref v) = negotiated.video {
                    mux_engine.add_track(
                        v.ssrc,
                        u64::from(v.clock_rate),
                        2_000_000,
                        Some(cname.clone()),
                        16,
                    );
                    mux_engine.set_track_codec(v.ssrc, v.payload_type, v.codec.as_sdp_name());
                    if let Some(rtx) = v.rtx {
                        mux_engine.configure_inbound_rtx(v.ssrc, rtx.payload_type, rtx.remote_ssrc);
                    }
                    if let Some(rem_ssrc) = v.remote_ssrc {
                        remote_video_ssrc = Some(rem_ssrc);
                        mux_engine.add_track(rem_ssrc, u64::from(v.clock_rate), 2_000_000, None, 1);
                    }

                    let rtpmap = RtpMap {
                        payload_type: v.payload_type,
                        encoding_name: v.codec.as_sdp_name().to_owned(),
                        clock_rate: u64::from(v.clock_rate),
                        encoding_params: None,
                    };
                    let fmtp = v.fmtp.as_ref().map(|params| FormatParameters {
                        fmt: v.payload_type,
                        params: params.clone(),
                    });
                    video_ingest = Some(RtpIngestTrackEngine::from_sdp(
                        SDPMediaType::Video,
                        &rtpmap,
                        fmtp.as_ref(),
                        256,
                        Duration::from_millis(200),
                    )?);
                }

                if let Some(ref a) = negotiated.audio {
                    mux_engine.add_track(
                        a.ssrc,
                        u64::from(a.clock_rate),
                        128_000,
                        Some(cname.clone()),
                        16,
                    );
                    mux_engine.set_track_codec(a.ssrc, a.payload_type, a.codec.as_sdp_name());
                    remote_audio_ssrc = a.remote_ssrc;

                    let rtpmap = RtpMap {
                        payload_type: a.payload_type,
                        encoding_name: a.codec.as_sdp_name().to_owned(),
                        clock_rate: u64::from(a.clock_rate),
                        encoding_params: a.codec.rtp_channels().map(u64::from),
                    };
                    let fmtp = a.fmtp.as_ref().map(|params| FormatParameters {
                        fmt: a.payload_type,
                        params: params.clone(),
                    });
                    audio_ingest = Some(RtpIngestTrackEngine::from_sdp(
                        SDPMediaType::Audio,
                        &rtpmap,
                        fmtp.as_ref(),
                        64,
                        Duration::from_millis(120),
                    )?);
                }
            }
            SessionRole::WhipPublish => {
                if let Some(ref v) = negotiated.video {
                    let rtpmap = RtpMap {
                        payload_type: v.payload_type,
                        encoding_name: v.codec.as_sdp_name().to_owned(),
                        clock_rate: u64::from(v.clock_rate),
                        encoding_params: None,
                    };
                    let fmtp = v.fmtp.as_ref().map(|params| FormatParameters {
                        fmt: v.payload_type,
                        params: params.clone(),
                    });

                    if v.simulcast_layers.len() >= 2 {
                        for layer in &v.simulcast_layers {
                            let Some(layer_ssrc) = layer.ssrc else {
                                continue;
                            };
                            mux_engine.add_track(
                                layer_ssrc,
                                u64::from(v.clock_rate),
                                2_500_000,
                                Some(cname.clone()),
                                512,
                            );
                            mux_engine.set_track_codec(
                                layer_ssrc,
                                v.payload_type,
                                v.codec.as_sdp_name(),
                            );
                            let layer_rtx = match (v.rtx, layer.rtx_ssrc) {
                                (Some(base_rtx), Some(rtx_ssrc)) => {
                                    mux_engine.configure_outbound_rtx(
                                        layer_ssrc,
                                        rtx_ssrc,
                                        base_rtx.payload_type,
                                        u64::from(v.clock_rate),
                                        Some(cname.clone()),
                                    );
                                    Some(NegotiatedRtx {
                                        payload_type: base_rtx.payload_type,
                                        ssrc: rtx_ssrc,
                                        remote_ssrc: None,
                                        rtx_time_ms: base_rtx.rtx_time_ms,
                                    })
                                }
                                _ => None,
                            };
                            whip_video_layers.push(WhipEgressLayerState {
                                rid: Some(layer.rid.clone()),
                                ssrc: layer_ssrc,
                                rtx: layer_rtx,
                                egress: RtpEgressTrackEngine::from_sdp(
                                    layer_ssrc,
                                    &rtpmap,
                                    fmtp.as_ref(),
                                    mtu,
                                )?,
                                last_ts_ms: None,
                            });
                        }
                    } else {
                        mux_engine.add_track(
                            v.ssrc,
                            u64::from(v.clock_rate),
                            2_500_000,
                            Some(cname.clone()),
                            512,
                        );
                        mux_engine.set_track_codec(v.ssrc, v.payload_type, v.codec.as_sdp_name());
                        if let Some(rtx) = v.rtx {
                            mux_engine.configure_outbound_rtx(
                                v.ssrc,
                                rtx.ssrc,
                                rtx.payload_type,
                                u64::from(v.clock_rate),
                                Some(cname.clone()),
                            );
                        }
                        whip_video_layers.push(WhipEgressLayerState {
                            rid: None,
                            ssrc: v.ssrc,
                            rtx: v.rtx,
                            egress: RtpEgressTrackEngine::from_sdp(
                                v.ssrc,
                                &rtpmap,
                                fmtp.as_ref(),
                                mtu,
                            )?,
                            last_ts_ms: None,
                        });
                    }
                }

                if let Some(ref a) = negotiated.audio {
                    mux_engine.add_track(
                        a.ssrc,
                        u64::from(a.clock_rate),
                        128_000,
                        Some(cname),
                        128,
                    );
                    mux_engine.set_track_codec(a.ssrc, a.payload_type, a.codec.as_sdp_name());
                    let rtpmap = RtpMap {
                        payload_type: a.payload_type,
                        encoding_name: a.codec.as_sdp_name().to_owned(),
                        clock_rate: u64::from(a.clock_rate),
                        encoding_params: a.codec.rtp_channels().map(u64::from),
                    };
                    let fmtp = a.fmtp.as_ref().map(|params| FormatParameters {
                        fmt: a.payload_type,
                        params: params.clone(),
                    });
                    audio_egress = Some(RtpEgressTrackEngine::from_sdp(
                        a.ssrc,
                        &rtpmap,
                        fmtp.as_ref(),
                        mtu,
                    )?);
                }
            }
        }

        ice.set_remote_credentials(
            negotiated.remote_ufrag.clone(),
            negotiated.remote_pwd.clone(),
        );

        let mut engine = Self {
            ice,
            cert,
            dtls,
            dtls_fingerprint_verified: false,
            srtp: None,
            negotiated,
            selected_pair: None,
            clock_anchor,
            mux_engine,
            twcc_receiver: TwccReceiver::with_epoch(now),
            outbound_twcc_seq: 1,
            mtu,
            initial_pli_sent: false,
            closed: false,
            next_maintenance_at: None,
            next_rtcp_report_at: None,
            video_ingest,
            audio_ingest,
            remote_video_ssrc,
            remote_audio_ssrc,
            video_lineage_ring: TrackLineageRing::default(),
            audio_lineage_ring: TrackLineageRing::default(),
            whip_video_layers,
            audio_egress,
            tap,
            tap_seq: TapSequencer::new(),
            transmits: VecDeque::new(),
            events: VecDeque::new(),
        };

        // Start STUN/TURN gathering and add remote candidates discovered in SDP Offer/Answer.
        let gather_poll = engine.ice.start_gathering(now);
        engine.process_ice_poll(now, gather_poll)?;

        if !engine.negotiated.remote_candidates.is_empty() {
            let rem_cands = engine.negotiated.remote_candidates.clone();
            let rem_poll = engine.ice.add_remote_candidates(now, &rem_cands);
            engine.process_ice_poll(now, rem_poll)?;
        }

        Ok(engine)
    }

    #[inline]
    pub fn ice(&self) -> &IceAgent {
        &self.ice
    }

    #[inline]
    pub fn negotiated(&self) -> &ClientNegotiatedSession {
        &self.negotiated
    }

    #[inline]
    pub fn is_srtp_ready(&self) -> bool {
        self.srtp.is_some()
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    #[inline]
    pub fn tap(&self) -> &T {
        &self.tap
    }

    #[inline]
    pub fn tap_mut(&mut self) -> &mut T {
        &mut self.tap
    }

    #[inline]
    pub fn mtu(&self) -> usize {
        self.mtu
    }

    pub fn pop_transmit(&mut self) -> Option<ClientTransmit> {
        self.transmits.pop_front()
    }

    pub fn pop_event(&mut self) -> Option<WebRtcClientEvent> {
        self.events.pop_front()
    }

    pub fn remote_tcp_passive_addrs(&self) -> Vec<SocketAddr> {
        self.ice.remote_tcp_passive_addrs()
    }

    /// Register an active outbound RFC 6544 / RFC 4571 TCP stream (`TransportId::Tcp(conn_id)`).
    pub fn register_tcp_active_connection(
        &mut self,
        now: Instant,
        conn_id: u64,
        local_addr: SocketAddr,
        remote_passive_addr: SocketAddr,
    ) -> WebRtcClientResult<()> {
        let poll =
            self.ice
                .register_tcp_active_connection(now, conn_id, local_addr, remote_passive_addr);
        self.process_ice_poll(now, poll)
    }

    /// Prepare an RFC 9725 §4.2 client-initiated zero-downtime ICE Restart `TrickleIceSdpFrag`.
    ///
    /// Optionally replaces local UDP `host` candidates when rebinding to a new local UDP port.
    pub fn prepare_ice_restart(
        &mut self,
        now: Instant,
        rebind_udp: Option<(&[IpAddr], u16)>,
    ) -> TrickleIceSdpFrag {
        if let Some((ips, new_port)) = rebind_udp {
            self.ice.replace_local_udp_host_candidates(ips, new_port);
        }
        let creds = self.ice.begin_ice_restart(now);
        let mid = self
            .negotiated
            .video
            .as_ref()
            .map(|v| v.mid.clone())
            .or_else(|| self.negotiated.audio.as_ref().map(|a| a.mid.clone()))
            .unwrap_or_else(|| "0".to_owned());

        TrickleIceSdpFrag {
            ice_ufrag: Some(creds.ufrag),
            ice_pwd: Some(creds.pwd),
            mid: Some(mid),
            candidates: self.ice.local_candidates().cloned().collect(),
            end_of_candidates: false,
        }
    }

    /// Complete a client-initiated ICE Restart using the server's `200 OK`
    /// `application/trickle-ice-sdpfrag` response body.
    pub fn apply_ice_restart_response(
        &mut self,
        now: Instant,
        sdpfrag_body: &str,
    ) -> WebRtcClientResult<()> {
        let frag = TrickleIceSdpFrag::parse(sdpfrag_body).map_err(WebRtcClientError::Protocol)?;
        let new_rem_ufrag = frag.ice_ufrag.ok_or_else(|| {
            WebRtcClientError::Protocol("ICE restart response missing a=ice-ufrag".into())
        })?;
        let new_rem_pwd = frag.ice_pwd.ok_or_else(|| {
            WebRtcClientError::Protocol("ICE restart response missing a=ice-pwd".into())
        })?;
        self.negotiated.remote_ufrag = new_rem_ufrag.clone();
        self.negotiated.remote_pwd = new_rem_pwd.clone();
        self.negotiated.remote_candidates = frag.candidates.clone();

        let poll = self
            .ice
            .complete_ice_restart(now, new_rem_ufrag, new_rem_pwd, &frag.candidates);
        self.process_ice_poll(now, poll)
    }

    /// Earliest monotonic timer deadline across ICE, DTLS, RTP gap watchdogs, NACK/TWCC maintenance, and RTCP.
    pub fn poll_timeout(&self) -> Option<Instant> {
        if self.closed {
            return None;
        }
        let mut earliest: Option<Instant> = None;
        let mut consider = |opt: Option<Instant>| {
            if let Some(t) = opt {
                earliest = Some(earliest.map_or(t, |cur| cur.min(t)));
            }
        };

        consider(self.ice.next_timeout());
        if self.selected_pair.is_some() {
            consider(self.dtls.next_timeout());
        }
        if let Some(ref vi) = self.video_ingest {
            consider(vi.poll_timeout());
        }
        if let Some(ref ai) = self.audio_ingest {
            consider(ai.poll_timeout());
        }
        consider(self.next_maintenance_at);
        consider(self.next_rtcp_report_at);

        earliest
    }

    /// Drive all Sans-I/O timers at `now`.
    pub fn handle_timeout(&mut self, now: Instant) -> WebRtcClientResult<()> {
        if self.closed {
            return Ok(());
        }

        if let Some(ice_t) = self.ice.next_timeout()
            && now >= ice_t
        {
            let poll = self.ice.handle_timeout(now);
            self.process_ice_poll(now, poll)?;
            if self.closed {
                return Ok(());
            }
        }

        if let Some(dtls_t) = self.dtls.next_timeout()
            && now >= dtls_t
            && self.selected_pair.is_some()
        {
            let poll = self.dtls.handle_timeout(now)?;
            self.process_dtls_poll(now, poll, self.ice.peer_addr())?;
            if self.closed {
                return Ok(());
            }
        }

        if let Some(mut vi_out) = self
            .video_ingest
            .as_mut()
            .filter(|vi| vi.poll_timeout().is_some_and(|t| now >= t))
            .map(|vi| vi.poll_watchdog(now))
            .transpose()?
        {
            self.emit_ingested_frames(now, true, &mut vi_out);
        }

        if let Some(mut ai_out) = self
            .audio_ingest
            .as_mut()
            .filter(|ai| ai.poll_timeout().is_some_and(|t| now >= t))
            .map(|ai| ai.poll_watchdog(now))
            .transpose()?
        {
            self.emit_ingested_frames(now, false, &mut ai_out);
        }

        if let Some(maint_at) = self.next_maintenance_at
            && now >= maint_at
        {
            self.next_maintenance_at = Some(now + MAINTENANCE_INTERVAL);
            if self.negotiated.role == SessionRole::WhepPlay {
                self.maybe_send_video_nack(now)?;
                self.maybe_send_twcc_feedback(now)?;
            }
        }

        if let Some(rtcp_at) = self.next_rtcp_report_at
            && now >= rtcp_at
        {
            self.next_rtcp_report_at = Some(now + RTCP_REPORT_INTERVAL);
            self.send_periodic_rtcp_reports(now)?;
        }

        Ok(())
    }

    /// Process an incoming UDP datagram or RFC 4571 TCP frame on `(transport_id, src_addr)`.
    pub fn handle_packet(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        data: &[u8],
    ) -> WebRtcClientResult<()> {
        if self.closed || data.is_empty() {
            return Ok(());
        }

        if self.ice.is_turn_server(src_addr) {
            let out = self.ice.handle_packet(now, transport_id, src_addr, data);
            self.process_ice_poll(now, out.poll)?;
            for (relay_idx, peer_addr, inner) in out.unwrapped_turn_packets {
                if T::ENABLED {
                    let id = self.tap_seq.next_unit_id();
                    self.tap.on_event(
                        now,
                        TapEvent::TransportUnit {
                            id,
                            direction: TapDir::Rx,
                            kind: TapTransportKind::TurnData {
                                peer_addr,
                                channel_number: None,
                            },
                            payload: Bytes::copy_from_slice(&inner),
                        },
                    );
                }
                self.dispatch_non_stun_payload(
                    now,
                    TransportId::TurnRelay(relay_idx),
                    peer_addr,
                    &inner,
                )?;
            }
            return Ok(());
        }

        match demux_packet(data) {
            DemuxKind::Stun => {
                if T::ENABLED && data.len() >= 20 {
                    let mut tx_id = [0u8; 12];
                    tx_id.copy_from_slice(&data[8..20]);
                    self.tap.on_event(
                        now,
                        TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
                            tx_id,
                            direction: TapDir::Rx,
                            peer_addr: src_addr,
                            is_retransmit: false,
                            rtt: None,
                            raw: Bytes::copy_from_slice(data),
                        }),
                    );
                }
                let out = self.ice.handle_packet(now, transport_id, src_addr, data);
                self.process_ice_poll(now, out.poll)?;
                for (relay_idx, peer_addr, inner) in out.unwrapped_turn_packets {
                    self.dispatch_non_stun_payload(
                        now,
                        TransportId::TurnRelay(relay_idx),
                        peer_addr,
                        &inner,
                    )?;
                }
            }
            DemuxKind::Dtls | DemuxKind::RtpOrRtcp => {
                self.dispatch_non_stun_payload(now, transport_id, src_addr, data)?;
            }
            DemuxKind::Unknown => {}
        }

        Ok(())
    }

    /// Send an encrypted SRTCP `PLI` requesting an immediate video keyframe from the WHEP server.
    pub fn request_keyframe(&mut self, now: Instant) -> WebRtcClientResult<()> {
        if self.negotiated.role != SessionRole::WhepPlay || self.srtp.is_none() {
            return Ok(());
        }
        let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) else {
            return Ok(());
        };
        let Some(media_ssrc) = self.remote_video_ssrc else {
            return Ok(());
        };

        self.mux_engine.record_pli_sent(local_v_ssrc);
        if T::ENABLED {
            self.tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::Feedback {
                    kind: "PLI",
                    direction: TapDir::Tx,
                    detail: format!("sender_ssrc={local_v_ssrc} media_ssrc={media_ssrc}"),
                }),
            );
        }
        let pli = RtpMuxedEngine::build_pli(local_v_ssrc, media_ssrc);
        let compound = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)))
            .build()?;
        self.send_rtcp_compound(now, &compound)
    }

    /// Packetize, header-extend (`mid`, `abs-send-time`, `transport-wide-cc`, `rtp-stream-id`),
    /// SRTP-encrypt, and queue an outbound `MediaFrame` on WHIP egress.
    pub fn push_media_frame(
        &mut self,
        now: Instant,
        mut frame: MediaFrame,
    ) -> WebRtcClientResult<()> {
        if self.negotiated.role != SessionRole::WhipPublish {
            return Ok(());
        }

        // Always feed `VideoConfig` into matching (or all) video packetizers even before DTLS completes
        // so out-of-band SPS/PPS/VPS/OBU sequence headers are cached without advancing sequence numbers!
        if matches!(frame, MediaFrame::VideoConfig { .. }) {
            let target_rid = frame.video_layer().map(str::to_owned);
            for layer in &mut self.whip_video_layers {
                if target_rid.is_none() || layer.rid == target_rid {
                    let _ = layer.egress.cache_config(frame.clone());
                }
            }
            return Ok(());
        }

        if self.srtp.is_none() || self.selected_pair.is_none() {
            return Ok(());
        }

        match &frame {
            MediaFrame::Video { frame_info, .. } => {
                if let Some(ref v) = self.negotiated.video
                    && frame_info.codec_id != VideoCodecCommon::from(v.codec)
                {
                    return Ok(());
                }
                if self.whip_video_layers.is_empty() {
                    return Ok(());
                }

                let is_keyframe = frame.is_video_key_frame();
                let target_idx = frame
                    .video_layer()
                    .and_then(|rid| {
                        self.whip_video_layers
                            .iter()
                            .position(|l| l.rid.as_deref() == Some(rid))
                    })
                    .unwrap_or(0);

                let mut ts_ms = frame.get_presentation_timestamp_ms();
                if let Some(prev) = self.whip_video_layers[target_idx].last_ts_ms
                    && ts_ms <= prev
                {
                    ts_ms = prev + 1;
                    frame.set_presentation_timestamp_ns(ts_ms * 1_000_000);
                }
                self.whip_video_layers[target_idx].last_ts_ms = Some(ts_ms);

                let rid_tag = self.whip_video_layers[target_idx].rid.clone();
                let packets = self.whip_video_layers[target_idx]
                    .egress
                    .packetize_frame(frame)?;
                if packets.is_empty() {
                    return Ok(());
                }

                let wall_now = self.clock_anchor.wall_at(now);
                let mut units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
                for mut rtp in packets {
                    self.attach_rtp_header_extensions(
                        &mut rtp,
                        wall_now,
                        rid_tag.as_deref(),
                        false,
                    );
                    if let Some(uid) = self.send_rtp_packet(now, &rtp, true, false)? {
                        units.push(uid);
                    }
                }

                if T::ENABLED && !units.is_empty() {
                    let frame_seq = self.tap_seq.next_frame_seq();
                    self.tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::FrameLineage {
                            frame_seq,
                            units,
                            missing_fragments: 0,
                            is_keyframe,
                        }),
                    );
                }
            }
            MediaFrame::Audio { frame_info, .. } => {
                if frame_info.codec_id != codec_common::audio::AudioCodecCommon::OPUS {
                    return Ok(());
                }
                let Some(ref mut a_egress) = self.audio_egress else {
                    return Ok(());
                };
                let packets = a_egress.packetize_frame(frame)?;
                if packets.is_empty() {
                    return Ok(());
                }

                let wall_now = self.clock_anchor.wall_at(now);
                let mut units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
                for mut rtp in packets {
                    self.attach_rtp_header_extensions(&mut rtp, wall_now, None, false);
                    if let Some(uid) = self.send_rtp_packet(now, &rtp, true, false)? {
                        units.push(uid);
                    }
                }

                if T::ENABLED && !units.is_empty() {
                    let frame_seq = self.tap_seq.next_frame_seq();
                    self.tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::FrameLineage {
                            frame_seq,
                            units,
                            missing_fragments: 0,
                            is_keyframe: false,
                        }),
                    );
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn dispatch_non_stun_payload(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        data: &[u8],
    ) -> WebRtcClientResult<()> {
        match demux_packet(data) {
            DemuxKind::Dtls => {
                let poll = self.dtls.handle_packet(now, data)?;
                self.process_dtls_poll(now, poll, Some(src_addr))?;
            }
            DemuxKind::RtpOrRtcp => {
                if self.srtp.is_none() {
                    return Ok(());
                }
                self.handle_srtp_or_srtcp(now, transport_id, src_addr, data)?;
            }
            DemuxKind::Stun | DemuxKind::Unknown => {}
        }
        Ok(())
    }

    fn process_ice_poll(&mut self, now: Instant, poll: IcePoll) -> WebRtcClientResult<()> {
        for tx in poll.transmits {
            if T::ENABLED && tx.bytes.len() >= 20 && demux_packet(&tx.bytes) == DemuxKind::Stun {
                let mut tx_id = [0u8; 12];
                tx_id.copy_from_slice(&tx.bytes[8..20]);
                self.tap.on_event(
                    now,
                    TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
                        tx_id,
                        direction: TapDir::Tx,
                        peer_addr: tx.dst,
                        is_retransmit: false,
                        rtt: None,
                        raw: tx.bytes.clone(),
                    }),
                );
            }
            self.transmits.push_back(ClientTransmit {
                transport_id: tx.transport_id,
                dst: tx.dst,
                is_media: false,
                bytes: tx.bytes,
            });
        }

        let mut newly_selected_first_time = false;
        let mut last_rtt = None;
        for ev in poll.events {
            match ev {
                IceEvent::StunRttSample(rtt) => {
                    last_rtt = Some(rtt);
                }
                IceEvent::LocalCandidateGathered(cand) => {
                    self.events
                        .push_back(WebRtcClientEvent::TrickleLocalCandidate(cand));
                }
                IceEvent::SelectedPairUpdated { prev, current } => {
                    if prev.is_none() {
                        newly_selected_first_time = true;
                    }
                    if T::ENABLED {
                        let local_str = self.ice.local_addr_for(current.transport_id).map_or_else(
                            || current.local_type.to_string(),
                            |a| format!("{a} ({})", current.local_type),
                        );
                        let remote_str = format!("{} ({})", current.peer_addr, current.remote_type);
                        self.tap.on_event(
                            now,
                            TapEvent::Handshake(TapHandshakeEvent::IcePairCheck {
                                local_cand: local_str,
                                remote_cand: remote_str,
                                direction: TapDir::Rx,
                                rtt: last_rtt,
                                nominated: current.nominated,
                            }),
                        );
                    }
                    self.selected_pair = Some(current);
                }
                IceEvent::EstablishTimedOut => {
                    self.mark_closed("ice_establish_timeout");
                }
                IceEvent::ConsentExpired => {
                    self.mark_closed("ice_consent_expired");
                }
                _ => {}
            }
        }

        if !self.closed
            && newly_selected_first_time
            && !self.dtls.is_server()
            && !self.dtls.is_connected()
        {
            let dtls_poll = self.dtls.handle_timeout(now)?;
            self.process_dtls_poll(now, dtls_poll, self.ice.peer_addr())?;
        }

        Ok(())
    }

    fn process_dtls_poll(
        &mut self,
        now: Instant,
        poll: DtlsPollResult,
        fallback_peer_addr: Option<SocketAddr>,
    ) -> WebRtcClientResult<()> {
        if let Some(ref peer_fp) = poll.peer_fingerprint {
            self.verify_peer_fingerprint(peer_fp)?;
        }
        for out in poll.outgoing_packets {
            self.queue_peer_packet(now, Bytes::from(out), false, fallback_peer_addr);
        }
        if poll.closed {
            self.mark_closed("dtls_close_notify");
            return Ok(());
        }
        if let Some((km, profile)) = poll.srtp_keys {
            if !self.dtls_fingerprint_verified {
                self.mark_closed("dtls_fingerprint_unverified");
                return Err(WebRtcClientError::Protocol(
                    "DTLS-SRTP keys exported without verified peer certificate fingerprint".into(),
                ));
            }
            if T::ENABLED {
                let peer_fp = self.dtls.peer_fingerprint().unwrap_or_default().to_owned();
                let key_export = self.tap.wants_keylog().then(|| km.clone());
                self.tap.on_event(
                    now,
                    TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                        srtp_profile: srtp_profile_name(profile).to_owned(),
                        peer_fingerprint: peer_fp,
                        srtp_keying_material: key_export,
                    }),
                );
            }

            self.srtp = Some(SrtpContextPair::from_dtls_keying_material(
                &km,
                profile,
                self.dtls.is_server(),
            )?);
            self.next_maintenance_at = Some(now + MAINTENANCE_INTERVAL);
            self.next_rtcp_report_at = Some(now + RTCP_REPORT_INTERVAL);
            self.events.push_back(WebRtcClientEvent::MediaEstablished);

            if self.negotiated.role == SessionRole::WhepPlay
                && self.remote_video_ssrc.is_some()
                && !self.initial_pli_sent
            {
                self.initial_pli_sent = true;
                let _ = self.request_keyframe(now);
            }
        }
        Ok(())
    }

    fn verify_peer_fingerprint(&mut self, actual_fp: &str) -> WebRtcClientResult<()> {
        match self.negotiated.remote_fingerprint.as_deref() {
            Some(expected) if expected.eq_ignore_ascii_case(actual_fp) => {
                self.dtls_fingerprint_verified = true;
                Ok(())
            }
            Some(expected) => {
                let msg =
                    format!("DTLS peer fingerprint mismatch: expected {expected}, got {actual_fp}");
                self.mark_closed("dtls_fingerprint_mismatch");
                Err(WebRtcClientError::Protocol(msg))
            }
            None => {
                self.mark_closed("dtls_fingerprint_missing");
                Err(WebRtcClientError::Protocol(
                    "missing expected remote DTLS fingerprint in SDP".into(),
                ))
            }
        }
    }

    fn mark_closed(&mut self, reason: &'static str) {
        if !self.closed {
            self.closed = true;
            self.events.push_back(WebRtcClientEvent::Closed(reason));
        }
    }

    fn wire_transport_for(
        &self,
        transport_id: TransportId,
        peer_addr: SocketAddr,
    ) -> RtpWireTransport {
        match transport_id {
            TransportId::Tcp(conn_id) => RtpWireTransport::TcpInterleaved {
                channel: (conn_id & 0xFF) as u8,
            },
            other => {
                let local = self
                    .ice
                    .local_addr_for(other)
                    .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0));
                RtpWireTransport::Udp {
                    local,
                    remote: peer_addr,
                }
            }
        }
    }

    fn active_wire_transport(&self) -> RtpWireTransport {
        match &self.selected_pair {
            Some(sel) => self.wire_transport_for(sel.transport_id, sel.peer_addr),
            None => RtpWireTransport::Udp {
                local: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                remote: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            },
        }
    }

    fn handle_srtp_or_srtcp(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        raw: &[u8],
    ) -> WebRtcClientResult<()> {
        let is_rtcp = is_rtcp_packet(raw);
        let plaintext = {
            let srtp = self.srtp.as_mut().expect("checked srtp.is_some()");
            let res = if is_rtcp {
                srtp.inbound.unprotect_rtcp(raw)
            } else {
                srtp.inbound.unprotect_rtp(raw)
            };
            match res {
                Ok(pt) => pt,
                Err(e) => {
                    tracing::debug!(
                        %src_addr,
                        is_rtcp,
                        "dropping invalid or replayed SRTP/SRTCP packet: {e}"
                    );
                    return Ok(());
                }
            }
        };

        let wire_transport = self.wire_transport_for(transport_id, src_addr);
        if is_rtcp && T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::Rtcp {
                        transport: wire_transport,
                    },
                    payload: Bytes::copy_from_slice(&plaintext),
                },
            );
        }

        let out = match self.mux_engine.on_incoming_packet(&plaintext, now) {
            Ok(out) => out,
            Err(e) => {
                tracing::debug!(
                    %src_addr,
                    is_rtcp,
                    "dropping malformed decrypted RTP/RTCP packet: {e}"
                );
                return Ok(());
            }
        };
        match out {
            MuxedPacketOutput::Rtp(rtp_pkt) => {
                let is_rtx = self
                    .negotiated
                    .video
                    .as_ref()
                    .and_then(|v| v.rtx)
                    .is_some_and(|r| rtp_pkt.header.payload_type == r.payload_type);

                let unit_id = if T::ENABLED {
                    let id = self.tap_seq.next_unit_id();
                    self.tap.on_event(
                        now,
                        TapEvent::TransportUnit {
                            id,
                            direction: TapDir::Rx,
                            kind: TapTransportKind::Rtp {
                                transport: wire_transport,
                                ssrc: rtp_pkt.header.ssrc,
                                payload_type: rtp_pkt.header.payload_type,
                                seq: rtp_pkt.header.sequence_number,
                                timestamp: rtp_pkt.header.timestamp,
                                marker: rtp_pkt.header.marker,
                                is_rtx,
                            },
                            payload: Bytes::copy_from_slice(&plaintext),
                        },
                    );
                    id
                } else {
                    TapUnitId(0)
                };

                if self.negotiated.role == SessionRole::WhepPlay {
                    self.handle_incoming_whep_rtp(now, rtp_pkt, is_rtx, unit_id)?;
                }
            }
            MuxedPacketOutput::Rtcp {
                feedback_events, ..
            } => {
                for ev in feedback_events {
                    self.handle_rtcp_feedback(now, ev)?;
                }
            }
            MuxedPacketOutput::Incomplete => {}
        }

        Ok(())
    }

    fn handle_incoming_whep_rtp(
        &mut self,
        now: Instant,
        rtp_pkt: RtpTrivialPacket,
        is_rtx: bool,
        unit_id: TapUnitId,
    ) -> WebRtcClientResult<()> {
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc
            && let Some(ref ext) = rtp_pkt.header.header_extension
            && let Ok(entries) = ext.parse_entries()
            && let Some(entry) = entries.iter().find(|e| e.id == twcc_id)
            && let Some(twcc_seq) = decode_transport_wide_cc(&entry.payload)
        {
            self.twcc_receiver.on_packet(twcc_seq, now);
        }

        if is_rtx {
            let Some((local_v_ssrc, v_pt)) = self
                .negotiated
                .video
                .as_ref()
                .map(|v| (v.ssrc, v.payload_type))
            else {
                return Ok(());
            };
            let rtx_seq = rtp_pkt.header.sequence_number;
            if let InboundRtxResult::Recovered {
                original_seq,
                packet: recovered_pkt,
                ..
            } = self.mux_engine.process_inbound_rtx(
                local_v_ssrc,
                self.remote_video_ssrc,
                v_pt,
                &rtp_pkt,
                now,
            ) {
                if T::ENABLED {
                    self.tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::RtxRecovered {
                            media_ssrc: recovered_pkt.header.ssrc,
                            rtx_seq,
                            recovered_seq: original_seq,
                        }),
                    );
                    self.video_lineage_ring
                        .record_rtx_repaired_unit(recovered_pkt.header.timestamp, unit_id);
                }
                if let Some(ref mut vi) = self.video_ingest {
                    let mut out = vi.push_rtp(now, recovered_pkt)?;
                    self.emit_ingested_frames(now, true, &mut out);
                }
            }
            return Ok(());
        }

        if let Some((local_v_ssrc, v_pt, v_clock)) = self
            .negotiated
            .video
            .as_ref()
            .map(|v| (v.ssrc, v.payload_type, v.clock_rate))
            && rtp_pkt.header.payload_type == v_pt
        {
            let rem_ssrc = rtp_pkt.header.ssrc;
            if self.remote_video_ssrc != Some(rem_ssrc) {
                self.remote_video_ssrc = Some(rem_ssrc);
                if !self.mux_engine.has_track(rem_ssrc) {
                    self.mux_engine
                        .add_track(rem_ssrc, u64::from(v_clock), 2_000_000, None, 1);
                }
                if !self.initial_pli_sent {
                    self.initial_pli_sent = true;
                    let _ = self.request_keyframe(now);
                }
            }
            self.mux_engine
                .record_remote_rtp_for_receiver(local_v_ssrc, &rtp_pkt, now);

            if T::ENABLED {
                self.video_lineage_ring.record_primary_packet(
                    u64::from(rem_ssrc),
                    rtp_pkt.header.sequence_number,
                    rtp_pkt.header.timestamp,
                    unit_id,
                    now,
                    &mut self.tap,
                );
            }

            if self.mux_engine.has_pending_loss(rem_ssrc) {
                self.maybe_send_video_nack(now)?;
            }

            if let Some(ref mut vi) = self.video_ingest {
                let mut out = vi.push_rtp(now, rtp_pkt)?;
                self.emit_ingested_frames(now, true, &mut out);
            }
            return Ok(());
        }

        if let Some((local_a_ssrc, a_pt)) = self
            .negotiated
            .audio
            .as_ref()
            .map(|a| (a.ssrc, a.payload_type))
            && rtp_pkt.header.payload_type == a_pt
        {
            let rem_ssrc = rtp_pkt.header.ssrc;
            self.remote_audio_ssrc = Some(rem_ssrc);
            self.mux_engine
                .record_remote_rtp_for_receiver(local_a_ssrc, &rtp_pkt, now);

            if T::ENABLED {
                self.audio_lineage_ring.record_primary_packet(
                    u64::from(rem_ssrc),
                    rtp_pkt.header.sequence_number,
                    rtp_pkt.header.timestamp,
                    unit_id,
                    now,
                    &mut self.tap,
                );
            }

            if let Some(ref mut ai) = self.audio_ingest {
                let mut out = ai.push_rtp(now, rtp_pkt)?;
                self.emit_ingested_frames(now, false, &mut out);
            }
        }

        Ok(())
    }

    fn emit_ingested_frames(&mut self, now: Instant, is_video: bool, out: &mut RtpIngestOutput) {
        let mut rtp_ts_iter = std::mem::take(&mut out.frame_rtp_timestamps).into_iter();
        for frame in out.frames.drain(..) {
            let rtp_ts = rtp_ts_iter.next().flatten();
            let frame_seq = self.tap_seq.next_frame_seq();
            if T::ENABLED {
                let is_kf = frame.is_video_key_frame();
                let (units, missing_fragments) = if frame.is_sequence_header() {
                    let ring = if is_video {
                        &self.video_lineage_ring
                    } else {
                        &self.audio_lineage_ring
                    };
                    let u = rtp_ts
                        .and_then(|ts| {
                            ring.buckets
                                .iter()
                                .find(|b| b.rtp_ts == ts)
                                .and_then(|b| b.units.first().copied())
                        })
                        .map_or_else(SmallVec::new, |u| smallvec![u]);
                    (u, 0)
                } else if is_video {
                    self.video_lineage_ring.take_for_rtp_ts(rtp_ts)
                } else {
                    self.audio_lineage_ring.take_for_rtp_ts(rtp_ts)
                };

                self.tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units,
                        missing_fragments,
                        is_keyframe: is_kf,
                    }),
                );
            }

            self.events
                .push_back(WebRtcClientEvent::MediaFrame(Box::new(
                    SequencedMediaFrame {
                        frame_seq,
                        received_at: now,
                        frame,
                    },
                )));
        }
    }

    fn handle_rtcp_feedback(
        &mut self,
        now: Instant,
        ev: RtpFeedbackEvent,
    ) -> WebRtcClientResult<()> {
        match ev {
            RtpFeedbackEvent::Nack {
                media_ssrc,
                lost_seqs,
                retransmit_packets,
                is_rtx,
                ..
            } => {
                if T::ENABLED {
                    self.tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::Feedback {
                            kind: "NACK",
                            direction: TapDir::Rx,
                            detail: format!("media_ssrc={media_ssrc} lost={lost_seqs:?}"),
                        }),
                    );
                }
                if self.negotiated.role != SessionRole::WhipPublish {
                    return Ok(());
                }
                let count = retransmit_packets.len() as u64;
                if count > 0 {
                    self.mux_engine.record_retransmitted(media_ssrc, count);
                }
                let rid = self
                    .whip_video_layers
                    .iter()
                    .find(|l| l.ssrc == media_ssrc)
                    .and_then(|l| l.rid.clone());
                let wall_now = self.clock_anchor.wall_at(now);
                for mut pkt in retransmit_packets {
                    self.attach_rtp_header_extensions(&mut pkt, wall_now, rid.as_deref(), is_rtx);
                    if is_rtx {
                        self.mux_engine.on_outgoing_rtx(media_ssrc, &pkt, now);
                    }
                    self.send_rtp_packet(now, &pkt, false, is_rtx)?;
                }
            }
            RtpFeedbackEvent::Pli { media_ssrc, .. } => {
                if T::ENABLED {
                    self.tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::Feedback {
                            kind: "PLI",
                            direction: TapDir::Rx,
                            detail: format!("media_ssrc={media_ssrc}"),
                        }),
                    );
                }
                let rid = self
                    .whip_video_layers
                    .iter()
                    .find(|l| l.ssrc == media_ssrc)
                    .and_then(|l| l.rid.clone());
                self.events
                    .push_back(WebRtcClientEvent::KeyframeRequested { media_ssrc, rid });
            }
            RtpFeedbackEvent::Fir { media_ssrc, .. } => {
                if T::ENABLED {
                    self.tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::Feedback {
                            kind: "FIR",
                            direction: TapDir::Rx,
                            detail: format!("media_ssrc={media_ssrc}"),
                        }),
                    );
                }
                let rid = self
                    .whip_video_layers
                    .iter()
                    .find(|l| l.ssrc == media_ssrc)
                    .and_then(|l| l.rid.clone());
                self.events
                    .push_back(WebRtcClientEvent::KeyframeRequested { media_ssrc, rid });
            }
        }
        Ok(())
    }

    fn maybe_send_video_nack(&mut self, now: Instant) -> WebRtcClientResult<()> {
        if self.negotiated.role != SessionRole::WhepPlay || self.srtp.is_none() {
            return Ok(());
        }
        let (Some(local_v_ssrc), Some(media_ssrc)) = (
            self.negotiated.video.as_ref().map(|v| v.ssrc),
            self.remote_video_ssrc,
        ) else {
            return Ok(());
        };

        let (maybe_nack, abandoned) = self.mux_engine.poll_nack_at(local_v_ssrc, media_ssrc, now);
        if !abandoned.is_empty()
            && let Some(ref mut vi) = self.video_ingest
        {
            let mut out = vi.mark_abandoned(&abandoned)?;
            self.emit_ingested_frames(now, true, &mut out);
        }

        if let Some(nack) = maybe_nack {
            if T::ENABLED {
                self.tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::Feedback {
                        kind: "NACK",
                        direction: TapDir::Tx,
                        detail: format!(
                            "media_ssrc={media_ssrc} lost={:?}",
                            nack.lost_sequence_numbers()
                        ),
                    }),
                );
            }
            let compound = RtcpCompoundPacket::builder()
                .packet(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(
                    nack,
                )))
                .build()?;
            self.send_rtcp_compound(now, &compound)?;
        }
        Ok(())
    }

    fn maybe_send_twcc_feedback(&mut self, now: Instant) -> WebRtcClientResult<()> {
        if self.negotiated.role != SessionRole::WhepPlay
            || self.srtp.is_none()
            || !self.negotiated.transport_cc
        {
            return Ok(());
        }
        let Some(media_ssrc) = self.remote_video_ssrc.or(self.remote_audio_ssrc) else {
            return Ok(());
        };
        let sender_ssrc = self
            .negotiated
            .video
            .as_ref()
            .map(|v| v.ssrc)
            .or_else(|| self.negotiated.audio.as_ref().map(|a| a.ssrc))
            .unwrap_or(1);

        if let Some(twcc) = self.twcc_receiver.build_feedback(sender_ssrc, media_ssrc) {
            if T::ENABLED {
                self.tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::Feedback {
                        kind: "TWCC",
                        direction: TapDir::Tx,
                        detail: format!("base_seq={}", twcc.base_sequence_number),
                    }),
                );
            }
            let compound = RtcpCompoundPacket::builder()
                .packet(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Twcc(
                    twcc,
                )))
                .build()?;
            self.send_rtcp_compound(now, &compound)?;
        }
        Ok(())
    }

    fn send_periodic_rtcp_reports(&mut self, now: Instant) -> WebRtcClientResult<()> {
        if self.srtp.is_none() {
            return Ok(());
        }
        match self.negotiated.role {
            SessionRole::WhepPlay => {
                if let Some(v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc)
                    && let Some(compound) =
                        self.mux_engine.build_rtcp_report(v_ssrc, now, Vec::new())?
                {
                    self.send_rtcp_compound(now, &compound)?;
                }
                if let Some(a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc)
                    && let Some(compound) =
                        self.mux_engine.build_rtcp_report(a_ssrc, now, Vec::new())?
                {
                    self.send_rtcp_compound(now, &compound)?;
                }
            }
            SessionRole::WhipPublish => {
                let layer_ssrcs: Vec<(u32, Option<u32>)> = self
                    .whip_video_layers
                    .iter()
                    .map(|l| (l.ssrc, l.rtx.map(|r| r.ssrc)))
                    .collect();
                for (ssrc, rtx_ssrc) in layer_ssrcs {
                    if let Some(compound) =
                        self.mux_engine.build_rtcp_report(ssrc, now, Vec::new())?
                    {
                        self.send_rtcp_compound(now, &compound)?;
                    }
                    if let Some(rs) = rtx_ssrc
                        && self.mux_engine.has_sent_rtp(rs)
                        && let Some(rtx_compound) =
                            self.mux_engine.build_rtcp_report(rs, now, Vec::new())?
                    {
                        self.send_rtcp_compound(now, &rtx_compound)?;
                    }
                }
                if let Some(a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc)
                    && let Some(compound) =
                        self.mux_engine.build_rtcp_report(a_ssrc, now, Vec::new())?
                {
                    self.send_rtcp_compound(now, &compound)?;
                }
            }
        }
        Ok(())
    }

    fn attach_rtp_header_extensions(
        &mut self,
        pkt: &mut RtpTrivialPacket,
        wall_now: SystemTime,
        rid: Option<&str>,
        is_rtx: bool,
    ) {
        if self.negotiated.extmap.is_empty() {
            return;
        }
        let mut entries = Vec::with_capacity(4);
        if let Some(mid_id) = self.negotiated.extmap.mid {
            let is_video_ssrc = self.whip_video_layers.iter().any(|l| {
                l.ssrc == pkt.header.ssrc || l.rtx.is_some_and(|r| r.ssrc == pkt.header.ssrc)
            });
            let mid = if is_video_ssrc {
                self.negotiated.video.as_ref().map(|v| v.mid.as_str())
            } else {
                self.negotiated
                    .audio
                    .as_ref()
                    .filter(|a| a.ssrc == pkt.header.ssrc)
                    .map(|a| a.mid.as_str())
            };
            if let Some(mid_str) = mid
                && !mid_str.is_empty()
            {
                entries.push(RtpHeaderExtensionEntry {
                    id: mid_id,
                    payload: Bytes::copy_from_slice(mid_str.as_bytes()),
                });
            }
        }
        if let Some(ast_id) = self.negotiated.extmap.abs_send_time {
            entries.push(RtpHeaderExtensionEntry {
                id: ast_id,
                payload: Bytes::copy_from_slice(&encode_abs_send_time(wall_now)),
            });
        }
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc {
            let seq = self.outbound_twcc_seq;
            self.outbound_twcc_seq = seq.wrapping_add(1);
            entries.push(RtpHeaderExtensionEntry {
                id: twcc_id,
                payload: Bytes::copy_from_slice(&encode_transport_wide_cc(seq)),
            });
        }
        if let Some(rid_str) = rid
            && !rid_str.is_empty()
        {
            let ext_id = if is_rtx {
                self.negotiated.extmap.repaired_rtp_stream_id
            } else {
                self.negotiated.extmap.rtp_stream_id
            };
            if let Some(id) = ext_id {
                entries.push(RtpHeaderExtensionEntry {
                    id,
                    payload: Bytes::copy_from_slice(rid_str.as_bytes()),
                });
            }
        }
        if !entries.is_empty()
            && let Ok(ext) = RtpHeaderExtension::from_entries(&entries)
        {
            pkt.header.set_extension(ext);
        }
    }

    fn send_rtp_packet(
        &mut self,
        now: Instant,
        pkt: &RtpTrivialPacket,
        record_history: bool,
        is_rtx: bool,
    ) -> WebRtcClientResult<Option<TapUnitId>> {
        if self.selected_pair.is_none() || self.srtp.is_none() {
            return Ok(None);
        }
        if record_history {
            self.mux_engine.on_outgoing_rtp(pkt, now);
        }
        let raw = pkt.encode_to_bytes()?;
        let unit_id = if T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            let transport = self.active_wire_transport();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::Rtp {
                        transport,
                        ssrc: pkt.header.ssrc,
                        payload_type: pkt.header.payload_type,
                        seq: pkt.header.sequence_number,
                        timestamp: pkt.header.timestamp,
                        marker: pkt.header.marker,
                        is_rtx,
                    },
                    payload: Bytes::copy_from_slice(&raw),
                },
            );
            Some(id)
        } else {
            None
        };

        let protected = self
            .srtp
            .as_mut()
            .expect("checked Some")
            .outbound
            .protect_rtp(&raw)?;
        self.queue_peer_packet(now, Bytes::from(protected), true, None);
        Ok(unit_id)
    }

    fn send_rtcp_compound(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> WebRtcClientResult<()> {
        if self.selected_pair.is_none() || self.srtp.is_none() {
            return Ok(());
        }
        let raw = compound.encode_to_bytes()?;
        if T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            let transport = self.active_wire_transport();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::Rtcp { transport },
                    payload: Bytes::copy_from_slice(&raw),
                },
            );
        }
        let protected = self
            .srtp
            .as_mut()
            .expect("checked Some")
            .outbound
            .protect_rtcp(&raw)?;
        self.queue_peer_packet(now, Bytes::from(protected), false, None);
        Ok(())
    }

    fn queue_peer_packet(
        &mut self,
        now: Instant,
        payload: Bytes,
        is_media: bool,
        fallback_peer_addr: Option<SocketAddr>,
    ) {
        if let Some((sel_tid, sel_peer_addr)) = self
            .selected_pair
            .as_ref()
            .map(|s| (s.transport_id, s.peer_addr))
        {
            match sel_tid {
                TransportId::TurnRelay(relay_index) => {
                    if let Some((base_tid, turn_server_addr, pkts)) =
                        self.ice
                            .wrap_turn_payload(now, relay_index, sel_peer_addr, &payload)
                    {
                        for pkt in pkts {
                            self.transmits.push_back(ClientTransmit {
                                transport_id: base_tid,
                                dst: turn_server_addr,
                                is_media,
                                bytes: pkt,
                            });
                        }
                    }
                }
                other_tid => {
                    self.transmits.push_back(ClientTransmit {
                        transport_id: other_tid,
                        dst: sel_peer_addr,
                        is_media,
                        bytes: payload,
                    });
                }
            }
        } else if !is_media && let Some(addr) = fallback_peer_addr {
            let tid = if addr.is_ipv4() {
                TransportId::UdpV4
            } else {
                TransportId::UdpV6
            };
            self.transmits.push_back(ClientTransmit {
                transport_id: tid,
                dst: addr,
                is_media: false,
                bytes: payload,
            });
        }
    }

    /// Reference to the session's self-signed DTLS certificate.
    #[inline]
    pub fn certificate(&self) -> &WebRtcCertificate {
        &self.cert
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use client_utils::tap::MemoryTap;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoFrameInfo, VideoFrameUnit},
    };
    use observability::ObservabilityHub;
    use rtp_formats::payload_types::RtpVideoCodec;
    use webrtc_proto::{
        ice::{IceAgentConfig, IceRole},
        negotiate::{
            NegotiateParams, WhepClientOfferParams, WhepMsidConfig, apply_client_offer_answer,
            build_client_local_candidates, build_whep_client_offer, negotiate_sdp,
        },
        types::IceMode,
    };
    use webrtc_server::{
        engine::{WebRtcPeerEngine, WebRtcPeerEvent},
        obs::WebRtcSessionObs,
    };

    use super::*;

    #[test]
    fn sans_io_whep_client_engine_rtx_recovery_frame_lineage_and_keylog_gating() {
        for export_keylog in [false, true] {
            let t0 = Instant::now();
            let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
            let cli_addr: SocketAddr = "127.0.0.1:51000".parse().unwrap();
            let srv_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
            let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];

            let cli_cert = WebRtcCertificate::generate().unwrap();
            let srv_cert = WebRtcCertificate::generate().unwrap();

            let mut cli_ice = IceAgent::new(
                t0,
                IceAgentConfig {
                    mode: IceMode::Full,
                    initial_role: IceRole::Controlling,
                    ..Default::default()
                },
            );
            cli_ice.add_local_host_candidates(&ips, cli_addr.port(), None);
            let cli_cands = build_client_local_candidates(&ips, Some(cli_addr.port()), false);

            let mut cli_neg = build_whep_client_offer(WhepClientOfferParams {
                local_ufrag: cli_ice.local_ufrag(),
                local_pwd: cli_ice.local_pwd(),
                cert_fingerprint: &cli_cert.sha256_fingerprint,
                local_candidates: &cli_cands,
                want_video: true,
                want_audio: false,
                preferred_video_codec: Some(RtpVideoCodec::Vp8),
                enable_trickle: true,
            })
            .unwrap();

            let mut srv_ice = IceAgent::new(t0, IceAgentConfig::default());
            srv_ice.add_local_host_candidates(&ips, srv_addr.port(), None);
            let srv_neg = negotiate_sdp(NegotiateParams {
                role: SessionRole::WhepPlay,
                offer_sdp: &cli_neg.local_sdp,
                local_ufrag: srv_ice.local_ufrag(),
                local_pwd: srv_ice.local_pwd(),
                cert_fingerprint: &srv_cert.sha256_fingerprint,
                candidate_ips: &ips,
                udp_port: srv_addr.port(),
                tcp_port: None,
                ice_mode: IceMode::Lite,
                has_video: true,
                has_audio: false,
                whep_msid: WhepMsidConfig {
                    preferred_video_codec: Some(VideoCodecCommon::VP8),
                    ..Default::default()
                },
            })
            .unwrap();
            srv_ice
                .set_remote_credentials(srv_neg.remote_ufrag.clone(), srv_neg.remote_pwd.clone());
            apply_client_offer_answer(&mut cli_neg, &srv_neg.answer_sdp).unwrap();

            let tap = MemoryTap::new().with_keylog(export_keylog);
            let mut cli_engine =
                WebRtcClientEngine::new(t0, anchor, cli_ice, cli_cert, cli_neg, 300, tap.clone())
                    .unwrap();

            let hub = ObservabilityHub::noop();
            let srv_obs = WebRtcSessionObs::register(
                &hub,
                "srv-whep".into(),
                "live/vp8".into(),
                IceMode::Lite,
                IceRole::Controlled,
                srv_ice.local_ufrag().to_owned(),
                &srv_neg,
                &ips,
                srv_addr.port(),
            );
            let mut srv_engine = WebRtcPeerEngine::new(
                "srv-whep".into(),
                anchor,
                srv_ice,
                srv_cert.dtls_cert,
                srv_neg,
                (Vec::new(), None),
                srv_obs,
            )
            .unwrap();
            srv_engine.start(t0).unwrap();

            // Drive STUN + DTLS 1.2 purely in memory until both engines are SRTP-ready!
            let mut now = t0;
            for _ in 0..20 {
                now += Duration::from_millis(2);
                while let Some(tx) = cli_engine.pop_transmit() {
                    srv_engine
                        .handle_packet(now, TransportId::UdpV4, cli_addr, &tx.bytes)
                        .unwrap();
                }
                while let Some(tx) = srv_engine.pop_transmit() {
                    cli_engine
                        .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                        .unwrap();
                }
                if cli_engine.is_srtp_ready() && srv_engine.is_srtp_ready() {
                    break;
                }
            }
            assert!(cli_engine.is_srtp_ready() && srv_engine.is_srtp_ready());
            while let Some(ev) = srv_engine.pop_event() {
                let _ = matches!(ev, WebRtcPeerEvent::RequestKeyFrame);
            }

            // Server sends a large 3000-byte VP8 keyframe split across 3 SRTP packets.
            let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
            raw_vp8.resize(3000, 0x42);
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(100),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from(raw_vp8.clone()),
                },
            };
            now += Duration::from_millis(10);
            srv_engine.push_egress_frame(now, kf).unwrap();

            let mut srtp_pkts = Vec::new();
            while let Some(tx) = srv_engine.pop_transmit() {
                if tx.is_media {
                    srtp_pkts.push(tx.bytes);
                }
            }
            assert_eq!(srtp_pkts.len(), 3);

            // Deliver packet 0, DROP packet 1, deliver packet 2 -> client must immediately emit SRTCP NACK,
            // server retransmits packet 1 wrapped in RFC 4588 RTX, client recovers & reassembles exact 3000-byte keyframe!
            cli_engine
                .handle_packet(now, TransportId::UdpV4, srv_addr, &srtp_pkts[0])
                .unwrap();
            cli_engine
                .handle_packet(
                    now + Duration::from_millis(2),
                    TransportId::UdpV4,
                    srv_addr,
                    &srtp_pkts[2],
                )
                .unwrap();

            // Forward client's SRTCP NACK to server -> server emits RFC 4588 RTX packet!
            now += Duration::from_millis(5);
            while let Some(tx) = cli_engine.pop_transmit() {
                srv_engine
                    .handle_packet(now, TransportId::UdpV4, cli_addr, &tx.bytes)
                    .unwrap();
            }
            let mut rtx_delivered = 0;
            while let Some(tx) = srv_engine.pop_transmit() {
                rtx_delivered += 1;
                cli_engine
                    .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                    .unwrap();
            }
            assert!(rtx_delivered >= 1, "server must emit RTX retransmission");

            let mut received_video = Vec::new();
            while let Some(ev) = cli_engine.pop_event() {
                if let WebRtcClientEvent::MediaFrame(seq_frame) = ev
                    && let MediaFrame::Video {
                        payload: VideoFrameUnit::Vp8 { frame },
                        ..
                    } = seq_frame.frame
                {
                    received_video.push((seq_frame.frame_seq, frame));
                }
            }
            assert_eq!(received_video.len(), 1);
            assert_eq!(received_video[0].1.as_ref(), raw_vp8.as_slice());

            // Verify WireTap telemetry: keylog gating, RtxRecovered, SequenceGap, and 3-unit FrameLineage!
            let events = tap.snapshot();
            let dtls_ev = events
                .iter()
                .find_map(|(_, ev)| match ev {
                    TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                        srtp_keying_material,
                        ..
                    }) => Some(srtp_keying_material.is_some()),
                    _ => None,
                })
                .expect("DtlsEstablished event");
            assert_eq!(dtls_ev, export_keylog);

            assert!(
                events
                    .iter()
                    .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::SequenceGap { .. })))
            );
            assert!(
                events
                    .iter()
                    .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::RtxRecovered { .. })))
            );
            let kf_frame_seq = received_video[0].0;
            let lineage = events
                .iter()
                .find_map(|(_, ev)| match ev {
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units,
                        missing_fragments,
                        is_keyframe,
                    }) if *frame_seq == kf_frame_seq => {
                        Some((units.len(), *missing_fragments, *is_keyframe))
                    }
                    _ => None,
                })
                .expect("FrameLineage for recovered VP8 keyframe");
            assert_eq!(lineage, (3, 0, true));
        }
    }

    #[test]
    fn replayed_or_invalid_srtp_packet_is_dropped_without_closing_session_and_dtls_timer_waits_for_ice()
     {
        let t0 = Instant::now();
        let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
        let cli_addr: SocketAddr = "127.0.0.1:51002".parse().unwrap();
        let srv_addr: SocketAddr = "127.0.0.1:8082".parse().unwrap();
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];

        let cli_cert = WebRtcCertificate::generate().unwrap();
        let srv_cert = WebRtcCertificate::generate().unwrap();

        let mut cli_ice = IceAgent::new(
            t0,
            IceAgentConfig {
                mode: IceMode::Full,
                initial_role: IceRole::Controlling,
                ..Default::default()
            },
        );
        cli_ice.add_local_host_candidates(&ips, cli_addr.port(), None);
        let cli_cands = build_client_local_candidates(&ips, Some(cli_addr.port()), false);
        let mut cli_neg = build_whep_client_offer(WhepClientOfferParams {
            local_ufrag: cli_ice.local_ufrag(),
            local_pwd: cli_ice.local_pwd(),
            cert_fingerprint: &cli_cert.sha256_fingerprint,
            local_candidates: &cli_cands,
            want_video: true,
            want_audio: false,
            preferred_video_codec: Some(RtpVideoCodec::Vp8),
            enable_trickle: false,
        })
        .unwrap();

        let mut srv_ice = IceAgent::new(t0, IceAgentConfig::default());
        srv_ice.add_local_host_candidates(&ips, srv_addr.port(), None);
        let srv_neg = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhepPlay,
            offer_sdp: &cli_neg.local_sdp,
            local_ufrag: srv_ice.local_ufrag(),
            local_pwd: srv_ice.local_pwd(),
            cert_fingerprint: &srv_cert.sha256_fingerprint,
            candidate_ips: &ips,
            udp_port: srv_addr.port(),
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig {
                preferred_video_codec: Some(VideoCodecCommon::VP8),
                ..Default::default()
            },
        })
        .unwrap();
        srv_ice.set_remote_credentials(srv_neg.remote_ufrag.clone(), srv_neg.remote_pwd.clone());
        apply_client_offer_answer(&mut cli_neg, &srv_neg.answer_sdp).unwrap();

        let mut cli_engine = WebRtcClientEngine::new(
            t0,
            anchor,
            cli_ice,
            cli_cert,
            cli_neg,
            1200,
            client_utils::tap::NoopTap,
        )
        .unwrap();

        // 1. Verify DTLS timer does NOT busy-spin while waiting for ICE (`selected_pair.is_none()`)
        let t1 = t0 + Duration::from_millis(1);
        cli_engine.handle_timeout(t1).unwrap();
        if let Some(next_dl) = cli_engine.poll_timeout() {
            assert!(
                next_dl > t1,
                "poll_timeout must not return an already-expired initial DTLS deadline {t0:?} at {t1:?}: got {next_dl:?}"
            );
        }

        // Complete ICE + DTLS handshake
        let hub = ObservabilityHub::noop();
        let srv_obs = WebRtcSessionObs::register(
            &hub,
            "srv-whep-replay".into(),
            "live/vp8".into(),
            IceMode::Lite,
            IceRole::Controlled,
            srv_ice.local_ufrag().to_owned(),
            &srv_neg,
            &ips,
            srv_addr.port(),
        );
        let mut srv_engine = WebRtcPeerEngine::new(
            "srv-whep-replay".into(),
            anchor,
            srv_ice,
            srv_cert.dtls_cert,
            srv_neg,
            (Vec::new(), None),
            srv_obs,
        )
        .unwrap();
        srv_engine.start(t0).unwrap();

        let mut now = t0;
        for _ in 0..20 {
            now += Duration::from_millis(2);
            while let Some(tx) = cli_engine.pop_transmit() {
                srv_engine
                    .handle_packet(now, TransportId::UdpV4, cli_addr, &tx.bytes)
                    .unwrap();
            }
            while let Some(tx) = srv_engine.pop_transmit() {
                cli_engine
                    .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                    .unwrap();
            }
            if cli_engine.is_srtp_ready() && srv_engine.is_srtp_ready() {
                break;
            }
        }
        assert!(cli_engine.is_srtp_ready() && srv_engine.is_srtp_ready());

        // 2. Send a VP8 keyframe packet, replay the EXACT same SRTP packet + corrupt bytes, then send a fresh keyframe!
        let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
        raw_vp8.resize(200, 0x42);
        let make_kf = |ts_ms: u64| MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from(raw_vp8.clone()),
            },
        };
        now += Duration::from_millis(10);
        srv_engine.push_egress_frame(now, make_kf(100)).unwrap();
        let pkt1 = loop {
            if let Some(tx) = srv_engine.pop_transmit()
                && tx.is_media
            {
                break tx.bytes;
            }
        };

        // First delivery succeeds
        cli_engine
            .handle_packet(now, TransportId::UdpV4, srv_addr, &pkt1)
            .unwrap();
        // Duplicate delivery hits SRTP replay protection -> must NOT error or close session!
        cli_engine
            .handle_packet(now, TransportId::UdpV4, srv_addr, &pkt1)
            .unwrap();
        // Forged/corrupted SRTP packet -> must NOT error or close session!
        let mut bad_pkt = pkt1.to_vec();
        *bad_pkt.last_mut().unwrap() ^= 0xFF;
        cli_engine
            .handle_packet(now, TransportId::UdpV4, srv_addr, &bad_pkt)
            .unwrap();
        assert!(!cli_engine.is_closed());

        // Fresh subsequent packet still decrypts & emits MediaFrame!
        now += Duration::from_millis(33);
        srv_engine.push_egress_frame(now, make_kf(133)).unwrap();
        while let Some(tx) = srv_engine.pop_transmit() {
            if tx.is_media {
                cli_engine
                    .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                    .unwrap();
            }
        }
        let mut video_count = 0usize;
        while let Some(ev) = cli_engine.pop_event() {
            if let WebRtcClientEvent::MediaFrame(sf) = ev
                && matches!(sf.frame, MediaFrame::Video { .. })
            {
                video_count += 1;
            }
        }
        assert_eq!(video_count, 2);
    }
}
