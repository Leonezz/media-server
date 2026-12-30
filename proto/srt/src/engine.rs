//! Pure Sans-I/O SRT v1.5 session state machine (`Caller`, `Listener`, `Rendezvous`).

use std::{
    collections::BTreeMap,
    net::IpAddr,
    time::{Duration, Instant},
};

use bytes::Bytes;
use srt_formats::{
    AckCif, ControlPacketHeader, ControlType, DataPacketHeader, DropReqCif, HandshakeCif,
    HandshakeType, HsExtension, HsV5Capabilities, KeySpec, KmCipher, KmErrorCode, KmKeyLen,
    KmMessage, KmPayload, MsgNumber, NakCif, PacketPosition, SRT_MAGIC_CODE, SeqNumber,
    SrtControlCif, SrtControlPacket, SrtDataPacket, SrtPacket, SrtRejectReason, hs_ext_flags,
    srt_flags,
};

use crate::{
    crypto::{HaicryptContext, Passphrase},
    errors::{SrtProtoError, SrtProtoResult},
    send_buffer::{BufferedPacket, SendBuffer},
    tsbpd::{SrtDelivery, TsbpdReceiver},
    url::SrtMode,
};

pub const SRT_VERSION_1_5_0: u32 = 0x0001_0500;
pub const SRT_DEFAULT_MTU: u32 = 1500;
pub const SRT_DEFAULT_FC: u32 = 8192;
pub const SRT_MAX_LIVE_PAYLOAD: usize = 1316; // 7 * 188-byte TS packets

const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(1000);
const FULL_ACK_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_NAK_INTERVAL: Duration = Duration::from_millis(25);
const HS_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const KM_REFRESH_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const MAX_KM_REFRESH_ATTEMPTS: u32 = 20;
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_millis(5000);
const MAX_REXMIT_PER_NAK: usize = 64;
const MAX_INFLIGHT_ACKS: usize = 64;
const DEFAULT_RTT_US: u32 = 100_000;
const DEFAULT_RTT_VAR_US: u32 = 50_000;

#[derive(Debug, Clone)]
pub struct SrtSessionConfig {
    pub local_socket_id: u32,
    pub mode: SrtMode,
    pub local_ip: IpAddr,
    pub peer_ip: IpAddr,
    pub stream_id: Option<String>,
    pub passphrase: Option<Passphrase>,
    pub require_encryption: bool,
    pub key_len: KmKeyLen,
    pub cipher: KmCipher,
    pub latency_ms: u16,
    pub tlpktdrop: bool,
    pub flow_window_pkts: u32,
    pub idle_timeout: Duration,
}

impl SrtSessionConfig {
    pub fn caller(local_socket_id: u32, local_ip: IpAddr, peer_ip: IpAddr) -> Self {
        Self {
            local_socket_id,
            mode: SrtMode::Caller,
            local_ip,
            peer_ip,
            stream_id: None,
            passphrase: None,
            require_encryption: false,
            key_len: KmKeyLen::Aes128,
            cipher: KmCipher::AesCtr,
            latency_ms: 120,
            tlpktdrop: true,
            flow_window_pkts: SRT_DEFAULT_FC,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }

    pub fn listener(local_socket_id: u32, local_ip: IpAddr, peer_ip: IpAddr) -> Self {
        Self {
            mode: SrtMode::Listener,
            ..Self::caller(local_socket_id, local_ip, peer_ip)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtEstablishedInfo {
    pub peer_socket_id: u32,
    pub negotiated_latency_ms: u16,
    pub encrypted: bool,
    pub stream_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum SrtAction {
    SendPacket(SrtPacket),
    DeliverPayload(SrtDelivery),
    Established(SrtEstablishedInfo),
    Closed(Option<SrtRejectReason>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtState {
    Init,
    InductionSent,
    ConclusionSent,
    WaveAHandSent,
    Connected,
    Closed,
}

struct PendingKmRefresh {
    key_spec: KeySpec,
    km_msg: KmMessage,
    last_sent_at: Instant,
    attempts: u32,
}

pub struct SrtSessionEngine {
    cfg: SrtSessionConfig,
    state: SrtState,
    peer_socket_id: u32,
    syn_cookie: u32,
    initial_seq: SeqNumber,
    next_send_seq: SeqNumber,
    next_msg_num: MsgNumber,
    ack_seq_no: u32,
    negotiated_latency_ms: u16,
    remote_stream_id: Option<String>,
    crypto: Option<HaicryptContext>,
    pending_km_refresh: Option<PendingKmRefresh>,
    km_initiated_by_peer: bool,
    peer_km_confirmed: bool,
    rdv_responded: bool,
    rdv_is_initiator: bool,
    send_buf: SendBuffer,
    recv_buf: TsbpdReceiver,
    base_instant: Instant,
    last_recv_at: Instant,
    last_send_at: Instant,
    last_full_ack_at: Instant,
    last_nak_at: Instant,
    last_hs_sent_at: Instant,
    hs_attempts: u32,
    unacked_recv_packets: u32,
    last_acked_seq: SeqNumber,
    inflight_acks: BTreeMap<u32, Instant>,
    rtt_us: u32,
    rtt_var_us: u32,
    has_rtt_sample: bool,
}

impl SrtSessionEngine {
    pub fn new(cfg: SrtSessionConfig, initial_seq: SeqNumber, now: Instant) -> Self {
        let cap = cfg.flow_window_pkts.max(64) as usize;
        let latency = Duration::from_millis(u64::from(cfg.latency_ms));
        Self {
            state: SrtState::Init,
            peer_socket_id: 0,
            syn_cookie: 0,
            initial_seq,
            next_send_seq: initial_seq,
            next_msg_num: MsgNumber::default(),
            ack_seq_no: 1,
            negotiated_latency_ms: cfg.latency_ms,
            remote_stream_id: None,
            crypto: None,
            pending_km_refresh: None,
            km_initiated_by_peer: false,
            peer_km_confirmed: false,
            rdv_responded: false,
            rdv_is_initiator: false,
            send_buf: SendBuffer::new(cap),
            recv_buf: TsbpdReceiver::new(cap, latency, cfg.tlpktdrop, initial_seq),
            base_instant: now,
            last_recv_at: now,
            last_send_at: now,
            last_full_ack_at: now,
            last_nak_at: now,
            last_hs_sent_at: now,
            hs_attempts: 0,
            unacked_recv_packets: 0,
            last_acked_seq: initial_seq,
            inflight_acks: BTreeMap::new(),
            rtt_us: DEFAULT_RTT_US,
            rtt_var_us: DEFAULT_RTT_VAR_US,
            has_rtt_sample: false,
            cfg,
        }
    }

    pub fn rtt_us(&self) -> u32 {
        self.rtt_us
    }

    pub fn rtt_var_us(&self) -> u32 {
        self.rtt_var_us
    }

    fn nak_interval(&self) -> Duration {
        if !self.has_rtt_sample {
            return DEFAULT_NAK_INTERVAL;
        }
        let us = u64::from(self.rtt_us).saturating_add(4 * u64::from(self.rtt_var_us));
        Duration::from_micros(us.clamp(20_000, 500_000))
    }

    fn rexmit_cooldown(&self) -> Duration {
        if !self.has_rtt_sample {
            return Duration::from_millis(10);
        }
        Duration::from_micros(u64::from(self.rtt_us / 2).clamp(10_000, 200_000))
    }

    fn has_unacked_recv(&self) -> bool {
        self.recv_buf.next_ack_seq() != self.last_acked_seq
    }

    fn tlpktdrop_max_age(&self) -> Duration {
        Duration::from_millis(u64::from(self.negotiated_latency_ms).max(40))
    }

    pub fn state(&self) -> SrtState {
        self.state
    }

    /// Switch the established stream to its read-idle budget without
    /// extending the last packet's receive timestamp.
    pub fn set_idle_timeout(&mut self, timeout: Duration) {
        self.cfg.idle_timeout = timeout;
    }

    /// At peer shutdown even a consumed DROPREQ can still truncate the tail.
    /// Earlier skips have already been handed off with the following payload.
    pub fn has_receive_gap(&self) -> bool {
        self.recv_buf.has_missing()
            || (self.state == SrtState::Closed && self.recv_buf.has_incomplete_tail())
    }

    pub fn local_socket_id(&self) -> u32 {
        self.cfg.local_socket_id
    }

    pub fn peer_socket_id(&self) -> u32 {
        self.peer_socket_id
    }

    pub fn is_encrypted(&self) -> bool {
        self.crypto.is_some()
    }

    pub fn remote_stream_id(&self) -> Option<&str> {
        self.remote_stream_id.as_deref()
    }

    pub fn negotiated_latency_ms(&self) -> u16 {
        self.negotiated_latency_ms
    }

    pub fn send_buffer_len(&self) -> usize {
        self.send_buf.len()
    }

    pub fn send_buffer_free(&self) -> usize {
        self.send_buf.capacity().saturating_sub(self.send_buf.len())
    }

    pub fn next_send_seq(&self) -> SeqNumber {
        self.next_send_seq
    }

    pub fn next_msg_num(&self) -> MsgNumber {
        self.next_msg_num
    }

    pub fn dropped_too_late(&self) -> u64 {
        self.recv_buf.dropped_too_late
    }

    #[inline]
    fn timestamp_us(&self, now: Instant) -> u32 {
        now.saturating_duration_since(self.base_instant).as_micros() as u32
    }

    fn make_control(
        &self,
        control_type: ControlType,
        tsi: u32,
        now: Instant,
        cif: SrtControlCif,
    ) -> SrtPacket {
        SrtPacket::Control(SrtControlPacket {
            header: ControlPacketHeader {
                control_type,
                subtype: 0,
                type_specific_info: tsi,
                timestamp_us: self.timestamp_us(now),
                dst_socket_id: self.peer_socket_id,
            },
            cif,
        })
    }

    fn build_base_hs(
        &self,
        hs_type: HandshakeType,
        version: u32,
        enc_field: u16,
        ext_field: u16,
    ) -> HandshakeCif {
        HandshakeCif {
            version,
            encryption_field: enc_field,
            extension_field: ext_field,
            initial_packet_seq: self.initial_seq.get(),
            max_transmission_unit: SRT_DEFAULT_MTU,
            max_flow_window_size: self.cfg.flow_window_pkts,
            handshake_type: hs_type,
            srt_socket_id: self.cfg.local_socket_id,
            syn_cookie: self.syn_cookie,
            peer_ip_raw: srt_formats::encode_hs_peer_ip(self.cfg.peer_ip),
            extensions: Vec::new(),
        }
    }

    fn build_induction_packet(&self, now: Instant) -> SrtPacket {
        let cif = self.build_base_hs(HandshakeType::Induction, 4, 0, 0);
        self.make_control(
            ControlType::Handshake,
            0,
            now,
            SrtControlCif::Handshake(Box::new(cif)),
        )
    }

    fn build_waveahand_packet(&self, now: Instant) -> SrtPacket {
        let cif = self.build_base_hs(HandshakeType::WaveAHand, 5, 0, 0);
        self.make_control(
            ControlType::Handshake,
            0,
            now,
            SrtControlCif::Handshake(Box::new(cif)),
        )
    }

    fn build_conclusion_packet(
        &mut self,
        hs_type: HandshakeType,
        is_req: bool,
        now: Instant,
    ) -> SrtProtoResult<SrtPacket> {
        let mut ext_field = hs_ext_flags::HSREQ;
        let mut extensions = Vec::new();
        let cap = HsV5Capabilities {
            srt_version: SRT_VERSION_1_5_0,
            srt_flags: srt_flags::DEFAULT_LIVE,
            recv_tsbpd_delay_ms: self.negotiated_latency_ms,
            send_tsbpd_delay_ms: self.negotiated_latency_ms,
        };
        extensions.push(if is_req {
            HsExtension::HsReq(cap)
        } else {
            HsExtension::HsRsp(cap)
        });

        let mut enc_field = 0u16;
        if let Some(pass) = &self.cfg.passphrase {
            let ctx = match self.crypto.take() {
                Some(existing) => existing,
                None => HaicryptContext::generate(self.cfg.key_len, self.cfg.cipher)?,
            };
            let km = ctx.build_km_message(pass)?;
            enc_field = ctx.key_len().encryption_field();
            ext_field |= hs_ext_flags::KMREQ;
            extensions.push(if is_req || !self.km_initiated_by_peer {
                HsExtension::KmReq(KmPayload::Message(km))
            } else {
                HsExtension::KmRsp(KmPayload::Message(km))
            });
            self.crypto = Some(ctx);
        }

        if is_req && let Some(sid) = &self.cfg.stream_id {
            ext_field |= hs_ext_flags::CONFIG;
            extensions.push(HsExtension::StreamId(srt_formats::RedactedStreamId(
                sid.clone(),
            )));
        }

        let mut cif = self.build_base_hs(hs_type, 5, enc_field, ext_field);
        cif.extensions = extensions;
        Ok(self.make_control(
            ControlType::Handshake,
            0,
            now,
            SrtControlCif::Handshake(Box::new(cif)),
        ))
    }

    /// Initiate handshake for `Caller` or `Rendezvous` sessions.
    pub fn start(&mut self, now: Instant) -> SrtProtoResult<Vec<SrtAction>> {
        self.last_hs_sent_at = now;
        self.hs_attempts = 1;
        match self.cfg.mode {
            SrtMode::Caller => {
                self.state = SrtState::InductionSent;
                Ok(vec![SrtAction::SendPacket(
                    self.build_induction_packet(now),
                )])
            }
            SrtMode::Rendezvous => {
                self.state = SrtState::WaveAHandSent;
                Ok(vec![SrtAction::SendPacket(
                    self.build_waveahand_packet(now),
                )])
            }
            SrtMode::Listener => Ok(Vec::new()),
        }
    }

    /// Build a stateless Listener Induction Response (`extension_field = 0x4A17`, no extensions).
    pub fn build_induction_response(
        local_ip: IpAddr,
        listener_socket_id: u32,
        syn_cookie: u32,
        caller_socket_id: u32,
        initial_seq: u32,
        now_us: u32,
    ) -> SrtPacket {
        let cif = HandshakeCif {
            version: 5,
            encryption_field: 0,
            extension_field: SRT_MAGIC_CODE,
            initial_packet_seq: initial_seq,
            max_transmission_unit: SRT_DEFAULT_MTU,
            max_flow_window_size: SRT_DEFAULT_FC,
            handshake_type: HandshakeType::Induction,
            srt_socket_id: listener_socket_id.max(1),
            syn_cookie,
            peer_ip_raw: srt_formats::encode_hs_peer_ip(local_ip),
            extensions: Vec::new(),
        };
        SrtPacket::Control(SrtControlPacket {
            header: ControlPacketHeader {
                control_type: ControlType::Handshake,
                subtype: 0,
                type_specific_info: 0,
                timestamp_us: now_us,
                dst_socket_id: caller_socket_id,
            },
            cif: SrtControlCif::Handshake(Box::new(cif)),
        })
    }

    /// Build a stateless Rejection handshake response (safe numeric reason code only).
    pub fn build_rejection(
        local_socket_id: u32,
        peer_socket_id: u32,
        reason: SrtRejectReason,
        local_ip: IpAddr,
        now_us: u32,
    ) -> SrtPacket {
        let cif = HandshakeCif {
            version: 5,
            encryption_field: 0,
            extension_field: 0,
            initial_packet_seq: 0,
            max_transmission_unit: SRT_DEFAULT_MTU,
            max_flow_window_size: SRT_DEFAULT_FC,
            handshake_type: HandshakeType::Rejection(reason),
            srt_socket_id: local_socket_id,
            syn_cookie: 0,
            peer_ip_raw: srt_formats::encode_hs_peer_ip(local_ip),
            extensions: Vec::new(),
        };
        SrtPacket::Control(SrtControlPacket {
            header: ControlPacketHeader {
                control_type: ControlType::Handshake,
                subtype: 0,
                type_specific_info: 0,
                timestamp_us: now_us,
                dst_socket_id: peer_socket_id,
            },
            cif: SrtControlCif::Handshake(Box::new(cif)),
        })
    }

    /// Process a Listener Conclusion request after SYN-cookie validation.
    pub fn accept_conclusion(
        &mut self,
        hs: &HandshakeCif,
        now: Instant,
    ) -> Result<Vec<SrtAction>, SrtRejectReason> {
        if hs.version != 5 || hs.handshake_type != HandshakeType::Conclusion {
            return Err(SrtRejectReason::Version);
        }
        self.peer_socket_id = hs.srt_socket_id;
        self.syn_cookie = hs.syn_cookie;
        self.remote_stream_id = hs.stream_id().map(str::to_owned);
        let peer_seq = SeqNumber::from_masked(hs.initial_packet_seq);
        self.initial_seq = peer_seq;
        self.next_send_seq = peer_seq;
        self.recv_buf = TsbpdReceiver::new(
            self.cfg.flow_window_pkts.max(64) as usize,
            Duration::from_millis(u64::from(self.cfg.latency_ms)),
            self.cfg.tlpktdrop,
            peer_seq,
        );
        self.last_acked_seq = peer_seq;

        if let Some(req) = hs.hs_req() {
            self.negotiated_latency_ms = self
                .cfg
                .latency_ms
                .max(req.recv_tsbpd_delay_ms)
                .max(req.send_tsbpd_delay_ms);
            self.recv_buf
                .set_latency(Duration::from_millis(u64::from(self.negotiated_latency_ms)));
        }

        // Handle HaiCrypt KMREQ negotiation (or initiate SEK when Caller pulls encrypted stream).
        match hs.km_req() {
            Some(KmPayload::Message(km)) => {
                let Some(pass) = &self.cfg.passphrase else {
                    return Err(SrtRejectReason::BadSecret);
                };
                if km.cipher != self.cfg.cipher || km.key_len != self.cfg.key_len {
                    return Err(SrtRejectReason::Unsecure);
                }
                match HaicryptContext::from_km_message(km, pass) {
                    Ok(ctx) => {
                        self.crypto = Some(ctx);
                        self.km_initiated_by_peer = true;
                    }
                    Err(SrtProtoError::BadSecret) => return Err(SrtRejectReason::BadSecret),
                    Err(_) => return Err(SrtRejectReason::Crypto),
                }
            }
            Some(KmPayload::Error(_)) => return Err(SrtRejectReason::Crypto),
            None => {
                if self.cfg.passphrase.is_some() {
                    if hs.encryption_field == 0 {
                        return Err(SrtRejectReason::Unsecure);
                    }
                    let key_len = KmKeyLen::from_encryption_field(hs.encryption_field)
                        .ok_or(SrtRejectReason::Crypto)?;
                    if key_len != self.cfg.key_len {
                        return Err(SrtRejectReason::Unsecure);
                    }
                    let ctx = HaicryptContext::generate(key_len, self.cfg.cipher)
                        .map_err(|_| SrtRejectReason::Crypto)?;
                    self.crypto = Some(ctx);
                    self.km_initiated_by_peer = false;
                } else if self.cfg.require_encryption {
                    return Err(SrtRejectReason::Unsecure);
                }
            }
        }

        let rsp = self
            .build_conclusion_packet(HandshakeType::Conclusion, false, now)
            .map_err(|_| SrtRejectReason::Crypto)?;
        self.state = SrtState::Connected;
        self.last_recv_at = now;
        self.last_send_at = now;
        Ok(vec![
            SrtAction::SendPacket(rsp),
            SrtAction::Established(SrtEstablishedInfo {
                peer_socket_id: self.peer_socket_id,
                negotiated_latency_ms: self.negotiated_latency_ms,
                encrypted: self.crypto.is_some(),
                stream_id: self.remote_stream_id.clone(),
            }),
        ])
    }

    /// Queue one live media payload (typically up to 7 * 188 = 1316 bytes of MPEG-TS).
    pub fn send_payload(&mut self, payload: Bytes, now: Instant) -> SrtProtoResult<Vec<SrtAction>> {
        if self.state != SrtState::Connected {
            return Err(SrtProtoError::Closed);
        }
        if payload.len() > SRT_MAX_LIVE_PAYLOAD {
            return Err(SrtProtoError::PayloadTooLarge {
                len: payload.len(),
                limit: SRT_MAX_LIVE_PAYLOAD,
            });
        }
        if self.send_buf.len() >= self.send_buf.capacity() {
            return Err(SrtProtoError::BufferFull {
                capacity: self.send_buf.capacity(),
            });
        }
        let seq = self.next_send_seq;
        let msg = self.next_msg_num;
        let ts_us = self.timestamp_us(now);

        let base_hdr = DataPacketHeader {
            seq_number: seq,
            position: PacketPosition::Solo,
            in_order: false,
            encryption: KeySpec::Unencrypted,
            retransmitted: false,
            msg_number: msg,
            timestamp_us: ts_us,
            dst_socket_id: self.peer_socket_id,
        };
        let (enc_flag, wire_payload) = match &self.crypto {
            Some(ctx) => {
                // Preserve active KK bits in HaiCrypt AES-GCM AAD (`libsrt` v1.5.3+).
                let aad = base_hdr
                    .with_encryption_and_rexmit(ctx.active_key(), false)
                    .encode_to_array();
                ctx.encrypt(seq, &aad, &payload)?
            }
            None => (KeySpec::Unencrypted, payload),
        };
        let header = base_hdr.with_encryption_and_rexmit(enc_flag, false);
        self.send_buf.push(BufferedPacket {
            seq,
            msg,
            timestamp_us: ts_us,
            sent_at: now,
            last_rexmit_at: None,
            encryption: enc_flag,
            payload: wire_payload.clone(),
        })?;
        self.next_send_seq = seq.next();
        self.next_msg_num = msg.next_nonzero();
        self.last_send_at = now;
        Ok(vec![SrtAction::SendPacket(SrtPacket::Data(
            SrtDataPacket {
                header,
                payload: wire_payload,
            },
        ))])
    }

    fn build_km_req_packet(&self, km: KmMessage, now: Instant) -> SrtPacket {
        SrtPacket::Control(SrtControlPacket {
            header: ControlPacketHeader {
                control_type: ControlType::UserDefined,
                subtype: 3,
                type_specific_info: 0,
                timestamp_us: self.timestamp_us(now),
                dst_socket_id: self.peer_socket_id,
            },
            cif: SrtControlCif::KmReq(KmPayload::Message(km)),
        })
    }

    /// Pre-announce a post-handshake HaiCrypt key refresh (`KMREQ`) in the inactive Even/Odd slot.
    /// Sending continues on the current active key until a matching `KMRSP` confirms the new slot.
    pub fn initiate_key_refresh(&mut self, now: Instant) -> SrtProtoResult<Vec<SrtAction>> {
        if self.state != SrtState::Connected {
            return Err(SrtProtoError::Closed);
        }
        let (Some(pass), Some(ctx)) = (&self.cfg.passphrase, self.crypto.as_mut()) else {
            return Err(SrtProtoError::Crypto("encryption not active"));
        };
        if self
            .pending_km_refresh
            .as_ref()
            .is_some_and(|pending| pending.attempts >= MAX_KM_REFRESH_ATTEMPTS)
        {
            self.pending_km_refresh = None;
            ctx.abort_pending_key();
        }
        let km = if let Some(pending) = &mut self.pending_km_refresh {
            pending.last_sent_at = now;
            pending.attempts = pending.attempts.saturating_add(1);
            pending.km_msg.clone()
        } else {
            let key_spec = ctx.prepare_inactive_key()?;
            let km = match ctx.build_km_message_for(key_spec, pass) {
                Ok(km) => km,
                Err(err) => {
                    ctx.abort_pending_key();
                    return Err(err);
                }
            };
            self.pending_km_refresh = Some(PendingKmRefresh {
                key_spec,
                km_msg: km.clone(),
                last_sent_at: now,
                attempts: 1,
            });
            km
        };
        self.last_send_at = now;
        Ok(vec![SrtAction::SendPacket(
            self.build_km_req_packet(km, now),
        )])
    }

    /// Feed one decoded inbound SRT packet into the engine.
    pub fn on_packet(&mut self, pkt: SrtPacket, now: Instant) -> SrtProtoResult<Vec<SrtAction>> {
        if self.state == SrtState::Closed {
            return Ok(Vec::new());
        }
        let dst_id = pkt.dst_socket_id();
        let allow_zero_dst = self.state != SrtState::Connected
            && matches!(
                pkt,
                SrtPacket::Control(ref c)
                    if matches!(
                        c.cif,
                        SrtControlCif::Handshake(ref hs)
                            if matches!(hs.handshake_type, HandshakeType::WaveAHand | HandshakeType::Induction)
                                || (self.cfg.mode == SrtMode::Rendezvous
                                    && hs.handshake_type == HandshakeType::Conclusion)
                    )
            );
        if dst_id != self.cfg.local_socket_id && !(allow_zero_dst && dst_id == 0) {
            return Ok(Vec::new());
        }
        match pkt {
            SrtPacket::Control(ctrl) => self.on_control(ctrl, now),
            SrtPacket::Data(data) => self.on_data(data, now),
        }
    }

    fn on_control(
        &mut self,
        ctrl: SrtControlPacket,
        now: Instant,
    ) -> SrtProtoResult<Vec<SrtAction>> {
        if !matches!(ctrl.cif, SrtControlCif::Handshake(_)) && self.state != SrtState::Connected {
            return Ok(Vec::new());
        }
        match ctrl.cif {
            SrtControlCif::Handshake(hs) => self.on_handshake(*hs, now),
            SrtControlCif::KeepAlive => {
                self.last_recv_at = now;
                Ok(Vec::new())
            }
            SrtControlCif::Ack(ack) => {
                self.last_recv_at = now;
                self.send_buf.acknowledge(ack.last_ack_seq);
                if !ack.is_light() && ctrl.header.type_specific_info != 0 {
                    self.last_send_at = now;
                    return Ok(vec![SrtAction::SendPacket(self.make_control(
                        ControlType::AckAck,
                        ctrl.header.type_specific_info,
                        now,
                        SrtControlCif::AckAck,
                    ))]);
                }
                Ok(Vec::new())
            }
            SrtControlCif::AckAck => {
                self.last_recv_at = now;
                let ack_id = ctrl.header.type_specific_info;
                if let Some(sent_at) = self.inflight_acks.remove(&ack_id) {
                    let sample_us = now
                        .saturating_duration_since(sent_at)
                        .as_micros()
                        .min(10_000_000) as u32;
                    if !self.has_rtt_sample {
                        self.rtt_us = sample_us;
                        self.rtt_var_us = sample_us / 2;
                        self.has_rtt_sample = true;
                    } else {
                        let diff = self.rtt_us.abs_diff(sample_us);
                        self.rtt_var_us =
                            (self.rtt_var_us.saturating_mul(3).saturating_add(diff)) / 4;
                        self.rtt_us = (self.rtt_us.saturating_mul(7).saturating_add(sample_us)) / 8;
                    }
                    self.inflight_acks.retain(|&id, _| id > ack_id);
                }
                Ok(Vec::new())
            }
            SrtControlCif::Nak(nak) => {
                self.last_recv_at = now;
                let cooldown = self.rexmit_cooldown();
                let mut actions = Vec::new();
                'entries: for entry in nak.entries {
                    let (start, end) = match entry {
                        srt_formats::NakEntry::Single(s) => (s, s),
                        srt_formats::NakEntry::Range { start, end } => (start, end),
                    };
                    let span = end.diff(start);
                    if !(0..=1024).contains(&span) {
                        continue;
                    }
                    let mut seq = start;
                    loop {
                        if actions.len() >= MAX_REXMIT_PER_NAK {
                            break 'entries;
                        }
                        if let Some(bp) = self.send_buf.lookup_mut(seq) {
                            let eligible = bp
                                .last_rexmit_at
                                .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown);
                            if eligible {
                                bp.last_rexmit_at = Some(now);
                                let hdr = DataPacketHeader {
                                    seq_number: bp.seq,
                                    position: PacketPosition::Solo,
                                    in_order: false,
                                    encryption: bp.encryption,
                                    retransmitted: true,
                                    msg_number: bp.msg,
                                    timestamp_us: bp.timestamp_us,
                                    dst_socket_id: self.peer_socket_id,
                                };
                                actions.push(SrtAction::SendPacket(SrtPacket::Data(
                                    SrtDataPacket {
                                        header: hdr,
                                        payload: bp.payload.clone(),
                                    },
                                )));
                                self.last_send_at = now;
                            }
                        }
                        if seq == end {
                            break;
                        }
                        seq = seq.next();
                    }
                }
                Ok(actions)
            }
            SrtControlCif::DropReq(dr) => {
                self.last_recv_at = now;
                self.recv_buf.apply_drop_req(dr.first_seq, dr.last_seq);
                Ok(Vec::new())
            }
            SrtControlCif::Shutdown => {
                self.last_recv_at = now;
                self.state = SrtState::Closed;
                Ok(self
                    .recv_buf
                    .finish()
                    .into_iter()
                    .map(SrtAction::DeliverPayload)
                    .chain(std::iter::once(SrtAction::Closed(None)))
                    .collect())
            }
            SrtControlCif::KmReq(km) => {
                self.last_recv_at = now;
                let reply_cif = match km {
                    KmPayload::Message(msg) => match (&self.cfg.passphrase, self.crypto.as_mut()) {
                        (None, _) => KmPayload::Error(KmErrorCode::NoSecret),
                        (Some(pass), Some(ctx)) => match ctx.apply_km_refresh(&msg, pass) {
                            Ok(()) => {
                                let overlaps_pending =
                                    self.pending_km_refresh.as_ref().is_some_and(|pending| {
                                        msg.key_spec == pending.key_spec
                                            || msg.key_spec == KeySpec::InvalidOrBoth
                                    });
                                if overlaps_pending {
                                    // Peer overwrote the pending slot; drop local pending state
                                    // without scrubbing the peer's newly installed SEK so a stale
                                    // KMRSP cannot promote the peer's key as active_key.
                                    self.pending_km_refresh = None;
                                }
                                KmPayload::Message(msg)
                            }
                            Err(SrtProtoError::BadSecret) => {
                                KmPayload::Error(KmErrorCode::BadSecret)
                            }
                            Err(_) => KmPayload::Error(KmErrorCode::BadCryptoMode),
                        },
                        (Some(_), None) => KmPayload::Error(KmErrorCode::BadCryptoMode),
                    },
                    KmPayload::Error(code) => KmPayload::Error(code),
                };
                self.last_send_at = now;
                Ok(vec![SrtAction::SendPacket(SrtPacket::Control(
                    SrtControlPacket {
                        header: ControlPacketHeader {
                            control_type: ControlType::UserDefined,
                            subtype: 4,
                            type_specific_info: 0,
                            timestamp_us: self.timestamp_us(now),
                            dst_socket_id: self.peer_socket_id,
                        },
                        cif: SrtControlCif::KmRsp(reply_cif),
                    },
                ))])
            }
            SrtControlCif::KmRsp(km) => {
                self.last_recv_at = now;
                match km {
                    KmPayload::Error(status) => {
                        self.pending_km_refresh = None;
                        if let Some(ctx) = self.crypto.as_mut() {
                            ctx.abort_pending_key();
                        }
                        return Err(Self::km_response_error(status));
                    }
                    KmPayload::Message(msg) => {
                        let matches = self.pending_km_refresh.as_ref().is_some_and(|pending| {
                            msg.key_spec == pending.key_spec
                                && msg.cipher == pending.km_msg.cipher
                                && msg.key_len == pending.km_msg.key_len
                                && msg.auth == pending.km_msg.auth
                                && msg.salt.0 == pending.km_msg.salt.0
                                && msg.wrapped_keys.0 == pending.km_msg.wrapped_keys.0
                        });
                        if matches
                            && let Some(pending) = self.pending_km_refresh.take()
                            && let Some(ctx) = self.crypto.as_mut()
                        {
                            let _ = ctx.commit_pending_key(pending.key_spec);
                        }
                    }
                }
                Ok(Vec::new())
            }
            SrtControlCif::PeerError(_)
            | SrtControlCif::CongestionWarning
            | SrtControlCif::Raw(_) => {
                self.last_recv_at = now;
                Ok(Vec::new())
            }
        }
    }

    fn km_response_error(status: KmErrorCode) -> SrtProtoError {
        match status {
            KmErrorCode::Unsecured | KmErrorCode::NoSecret => SrtProtoError::Unsecure,
            KmErrorCode::BadSecret => SrtProtoError::BadSecret,
            KmErrorCode::BadCryptoMode => SrtProtoError::Crypto("incompatible peer crypto mode"),
            KmErrorCode::Unknown(_) => SrtProtoError::Crypto("unknown KMRSP status"),
        }
    }

    fn verify_peer_km_rsp(&mut self, hs: &HandshakeCif) -> SrtProtoResult<()> {
        let Some(pass) = self.cfg.passphrase.clone() else {
            if self.cfg.require_encryption {
                self.crypto = None;
                self.state = SrtState::Closed;
                return Err(SrtProtoError::Unsecure);
            }
            return Ok(());
        };
        let km = match hs.km_rsp() {
            Some(KmPayload::Message(km)) => Ok(km),
            Some(KmPayload::Error(status)) => Err(Self::km_response_error(*status)),
            None => Err(SrtProtoError::Unsecure),
        }
        .inspect_err(|_| {
            self.crypto = None;
            self.state = SrtState::Closed;
        })?;
        if km.cipher != self.cfg.cipher || km.key_len != self.cfg.key_len {
            self.crypto = None;
            self.state = SrtState::Closed;
            return Err(SrtProtoError::Unsecure);
        }
        let ctx = HaicryptContext::from_km_message(km, &pass).inspect_err(|_| {
            self.crypto = None;
            self.state = SrtState::Closed;
        })?;
        self.crypto = Some(ctx);
        self.peer_km_confirmed = true;
        Ok(())
    }

    fn respond_to_rdv_conclusion(
        &mut self,
        hs: &HandshakeCif,
        now: Instant,
    ) -> SrtProtoResult<Vec<SrtAction>> {
        if hs.srt_socket_id == self.cfg.local_socket_id {
            let rej = Self::build_rejection(
                self.cfg.local_socket_id,
                hs.srt_socket_id,
                SrtRejectReason::RdvCookie,
                self.cfg.local_ip,
                self.timestamp_us(now),
            );
            self.state = SrtState::Closed;
            return Ok(vec![
                SrtAction::SendPacket(rej),
                SrtAction::Closed(Some(SrtRejectReason::RdvCookie)),
            ]);
        }
        self.peer_socket_id = hs.srt_socket_id;
        let peer_seq = SeqNumber::from_masked(hs.initial_packet_seq);
        self.recv_buf = TsbpdReceiver::new(
            self.cfg.flow_window_pkts.max(64) as usize,
            Duration::from_millis(u64::from(self.cfg.latency_ms)),
            self.cfg.tlpktdrop,
            peer_seq,
        );
        self.last_acked_seq = peer_seq;
        if let Some(req) = hs.hs_req() {
            self.negotiated_latency_ms = self
                .cfg
                .latency_ms
                .max(req.recv_tsbpd_delay_ms)
                .max(req.send_tsbpd_delay_ms);
            self.recv_buf
                .set_latency(Duration::from_millis(u64::from(self.negotiated_latency_ms)));
        }
        match hs.km_req() {
            Some(KmPayload::Message(km)) => {
                let Some(pass) = &self.cfg.passphrase else {
                    let rej = Self::build_rejection(
                        self.cfg.local_socket_id,
                        hs.srt_socket_id,
                        SrtRejectReason::BadSecret,
                        self.cfg.local_ip,
                        self.timestamp_us(now),
                    );
                    self.state = SrtState::Closed;
                    return Ok(vec![
                        SrtAction::SendPacket(rej),
                        SrtAction::Closed(Some(SrtRejectReason::BadSecret)),
                    ]);
                };
                if km.cipher != self.cfg.cipher || km.key_len != self.cfg.key_len {
                    let rej = Self::build_rejection(
                        self.cfg.local_socket_id,
                        hs.srt_socket_id,
                        SrtRejectReason::Unsecure,
                        self.cfg.local_ip,
                        self.timestamp_us(now),
                    );
                    self.state = SrtState::Closed;
                    return Ok(vec![
                        SrtAction::SendPacket(rej),
                        SrtAction::Closed(Some(SrtRejectReason::Unsecure)),
                    ]);
                }
                match HaicryptContext::from_km_message(km, pass) {
                    Ok(ctx) => {
                        self.crypto = Some(ctx);
                        self.km_initiated_by_peer = true;
                        self.peer_km_confirmed = true;
                    }
                    Err(SrtProtoError::BadSecret) => {
                        let rej = Self::build_rejection(
                            self.cfg.local_socket_id,
                            hs.srt_socket_id,
                            SrtRejectReason::BadSecret,
                            self.cfg.local_ip,
                            self.timestamp_us(now),
                        );
                        self.state = SrtState::Closed;
                        return Ok(vec![
                            SrtAction::SendPacket(rej),
                            SrtAction::Closed(Some(SrtRejectReason::BadSecret)),
                        ]);
                    }
                    Err(e) => return Err(e),
                }
            }
            Some(KmPayload::Error(_)) => {
                self.state = SrtState::Closed;
                return Err(SrtProtoError::BadSecret);
            }
            None => {
                if self.cfg.passphrase.is_some() || self.cfg.require_encryption {
                    let rej = Self::build_rejection(
                        self.cfg.local_socket_id,
                        hs.srt_socket_id,
                        SrtRejectReason::Unsecure,
                        self.cfg.local_ip,
                        self.timestamp_us(now),
                    );
                    self.state = SrtState::Closed;
                    return Ok(vec![
                        SrtAction::SendPacket(rej),
                        SrtAction::Closed(Some(SrtRejectReason::Unsecure)),
                    ]);
                }
            }
        }
        let rsp = self.build_conclusion_packet(HandshakeType::Conclusion, false, now)?;
        self.rdv_responded = true;
        self.rdv_is_initiator = false;
        self.state = SrtState::ConclusionSent;
        self.last_hs_sent_at = now;
        self.last_send_at = now;
        Ok(vec![SrtAction::SendPacket(rsp)])
    }

    fn on_handshake(&mut self, hs: HandshakeCif, now: Instant) -> SrtProtoResult<Vec<SrtAction>> {
        if self.state == SrtState::Connected
            && matches!(hs.handshake_type, HandshakeType::Rejection(_))
        {
            // A late handshake response cannot tear down an established data session.
            return Ok(Vec::new());
        }
        self.last_recv_at = now;
        if let HandshakeType::Rejection(reason) = hs.handshake_type {
            self.state = SrtState::Closed;
            return Ok(vec![SrtAction::Closed(Some(reason))]);
        }
        match self.state {
            SrtState::InductionSent if hs.handshake_type == HandshakeType::Induction => {
                if hs.extension_field != SRT_MAGIC_CODE {
                    return Err(SrtProtoError::InvalidHandshake("missing SRT magic 0x4A17"));
                }
                self.syn_cookie = hs.syn_cookie;
                let concl = self.build_conclusion_packet(HandshakeType::Conclusion, true, now)?;
                self.state = SrtState::ConclusionSent;
                self.last_hs_sent_at = now;
                self.last_send_at = now;
                Ok(vec![SrtAction::SendPacket(concl)])
            }
            SrtState::ConclusionSent
                if hs.handshake_type == HandshakeType::Conclusion
                    && self.cfg.mode == SrtMode::Caller =>
            {
                self.peer_socket_id = hs.srt_socket_id;
                let peer_seq = SeqNumber::from_masked(hs.initial_packet_seq);
                self.recv_buf = TsbpdReceiver::new(
                    self.cfg.flow_window_pkts.max(64) as usize,
                    Duration::from_millis(u64::from(self.negotiated_latency_ms)),
                    self.cfg.tlpktdrop,
                    peer_seq,
                );
                self.last_acked_seq = peer_seq;
                if let Some(rsp) = hs.hs_rsp() {
                    self.negotiated_latency_ms = self
                        .negotiated_latency_ms
                        .max(rsp.recv_tsbpd_delay_ms)
                        .max(rsp.send_tsbpd_delay_ms);
                    self.recv_buf
                        .set_latency(Duration::from_millis(u64::from(self.negotiated_latency_ms)));
                }
                self.verify_peer_km_rsp(&hs)?;
                self.state = SrtState::Connected;
                Ok(vec![SrtAction::Established(SrtEstablishedInfo {
                    peer_socket_id: self.peer_socket_id,
                    negotiated_latency_ms: self.negotiated_latency_ms,
                    encrypted: self.crypto.is_some(),
                    stream_id: None,
                })])
            }
            SrtState::WaveAHandSent if hs.handshake_type == HandshakeType::WaveAHand => {
                if hs.srt_socket_id == self.cfg.local_socket_id {
                    let rej = Self::build_rejection(
                        self.cfg.local_socket_id,
                        hs.srt_socket_id,
                        SrtRejectReason::RdvCookie,
                        self.cfg.local_ip,
                        self.timestamp_us(now),
                    );
                    self.state = SrtState::Closed;
                    return Ok(vec![
                        SrtAction::SendPacket(rej),
                        SrtAction::Closed(Some(SrtRejectReason::RdvCookie)),
                    ]);
                }
                self.peer_socket_id = hs.srt_socket_id;
                if self.cfg.local_socket_id > hs.srt_socket_id {
                    self.rdv_is_initiator = true;
                    let concl =
                        self.build_conclusion_packet(HandshakeType::Conclusion, true, now)?;
                    self.state = SrtState::ConclusionSent;
                    self.last_hs_sent_at = now;
                    self.last_send_at = now;
                    Ok(vec![SrtAction::SendPacket(concl)])
                } else {
                    // Responder waits for Initiator's Conclusion(HSREQ + KMREQ).
                    self.rdv_is_initiator = false;
                    Ok(Vec::new())
                }
            }
            SrtState::WaveAHandSent
                if hs.handshake_type == HandshakeType::Conclusion
                    && self.cfg.mode == SrtMode::Rendezvous =>
            {
                if hs.srt_socket_id < self.cfg.local_socket_id {
                    return Ok(Vec::new());
                }
                self.respond_to_rdv_conclusion(&hs, now)
            }
            SrtState::ConclusionSent
                if hs.handshake_type == HandshakeType::Conclusion
                    && self.cfg.mode == SrtMode::Rendezvous =>
            {
                if self.rdv_is_initiator {
                    self.peer_socket_id = hs.srt_socket_id;
                    let peer_seq = SeqNumber::from_masked(hs.initial_packet_seq);
                    self.recv_buf = TsbpdReceiver::new(
                        self.cfg.flow_window_pkts.max(64) as usize,
                        Duration::from_millis(u64::from(self.negotiated_latency_ms)),
                        self.cfg.tlpktdrop,
                        peer_seq,
                    );
                    self.last_acked_seq = peer_seq;
                    if let Some(rsp) = hs.hs_rsp() {
                        self.negotiated_latency_ms = self
                            .negotiated_latency_ms
                            .max(rsp.recv_tsbpd_delay_ms)
                            .max(rsp.send_tsbpd_delay_ms);
                        self.recv_buf.set_latency(Duration::from_millis(u64::from(
                            self.negotiated_latency_ms,
                        )));
                    }
                    self.verify_peer_km_rsp(&hs)?;
                    let agreement = self.make_control(
                        ControlType::Handshake,
                        0,
                        now,
                        SrtControlCif::Handshake(Box::new(self.build_base_hs(
                            HandshakeType::Agreement,
                            5,
                            0,
                            0,
                        ))),
                    );
                    self.state = SrtState::Connected;
                    self.last_send_at = now;
                    Ok(vec![
                        SrtAction::SendPacket(agreement),
                        SrtAction::Established(SrtEstablishedInfo {
                            peer_socket_id: self.peer_socket_id,
                            negotiated_latency_ms: self.negotiated_latency_ms,
                            encrypted: self.crypto.is_some(),
                            stream_id: self.remote_stream_id.clone(),
                        }),
                    ])
                } else {
                    self.respond_to_rdv_conclusion(&hs, now)
                }
            }
            SrtState::ConclusionSent
                if hs.handshake_type == HandshakeType::Agreement
                    && self.cfg.mode == SrtMode::Rendezvous
                    && self.rdv_responded =>
            {
                self.state = SrtState::Connected;
                Ok(vec![SrtAction::Established(SrtEstablishedInfo {
                    peer_socket_id: self.peer_socket_id,
                    negotiated_latency_ms: self.negotiated_latency_ms,
                    encrypted: self.crypto.is_some(),
                    stream_id: self.remote_stream_id.clone(),
                })])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn on_data(&mut self, data: SrtDataPacket, now: Instant) -> SrtProtoResult<Vec<SrtAction>> {
        let mut newly_established = None;
        if self.state != SrtState::Connected {
            if self.cfg.mode == SrtMode::Rendezvous
                && self.state == SrtState::ConclusionSent
                && self.rdv_responded
                && data.header.dst_socket_id == self.cfg.local_socket_id
            {
                // Implicitly complete Rendezvous Responder on first valid Data packet.
                newly_established = Some(SrtEstablishedInfo {
                    peer_socket_id: self.peer_socket_id,
                    negotiated_latency_ms: self.negotiated_latency_ms,
                    encrypted: self.crypto.is_some(),
                    stream_id: self.remote_stream_id.clone(),
                });
            } else {
                return Ok(Vec::new());
            }
        }
        let plain = match data.header.encryption {
            KeySpec::Unencrypted => {
                if self.crypto.is_some() {
                    return Err(SrtProtoError::Unsecure);
                }
                data.payload
            }
            key_spec => {
                let ctx = self.crypto.as_ref().ok_or(SrtProtoError::BadSecret)?;
                // Preserve KK bits in HaiCrypt AES-GCM AAD; clear only retransmitted bit.
                let aad = data
                    .header
                    .with_encryption_and_rexmit(key_spec, false)
                    .encode_to_array();
                ctx.decrypt(key_spec, data.header.seq_number, &aad, &data.payload)?
            }
        };

        self.last_recv_at = now;
        let mut actions = Vec::new();
        if let Some(info) = newly_established {
            self.state = SrtState::Connected;
            actions.push(SrtAction::Established(info));
        }
        let immediate_naks =
            self.recv_buf
                .insert(data.header.seq_number, data.header.timestamp_us, plain, now)?;
        if !immediate_naks.is_empty() {
            actions.push(SrtAction::SendPacket(self.make_control(
                ControlType::Nak,
                0,
                now,
                SrtControlCif::Nak(NakCif {
                    entries: immediate_naks,
                }),
            )));
            self.last_nak_at = now;
            self.last_send_at = now;
        }
        self.unacked_recv_packets += 1;
        if self.unacked_recv_packets >= 64 {
            self.unacked_recv_packets = 0;
            let ack_seq = self.recv_buf.next_ack_seq();
            self.last_acked_seq = ack_seq;
            actions.push(SrtAction::SendPacket(self.make_control(
                ControlType::Ack,
                0,
                now,
                SrtControlCif::Ack(AckCif::light(ack_seq)),
            )));
            self.last_send_at = now;
        }

        for payload in self.recv_buf.poll_deliver(now) {
            actions.push(SrtAction::DeliverPayload(payload));
        }
        Ok(actions)
    }

    /// Build a graceful `Shutdown` control packet and transition to `Closed`.
    pub fn close(&mut self, now: Instant) -> Vec<SrtAction> {
        if self.state == SrtState::Closed {
            return Vec::new();
        }
        self.state = SrtState::Closed;
        vec![SrtAction::SendPacket(self.make_control(
            ControlType::Shutdown,
            0,
            now,
            SrtControlCif::Shutdown,
        ))]
    }

    /// Advance timers: handshake retries, TSBPD delivery, periodic ACK/NAK, TLPKTDROP, keepalive, idle timeout.
    pub fn poll(&mut self, now: Instant) -> SrtProtoResult<Vec<SrtAction>> {
        if self.state == SrtState::Closed {
            return Ok(Vec::new());
        }
        if now.saturating_duration_since(self.last_recv_at) >= self.cfg.idle_timeout {
            self.state = SrtState::Closed;
            return Err(SrtProtoError::Timeout);
        }

        let mut actions = Vec::new();
        match self.state {
            SrtState::InductionSent | SrtState::ConclusionSent | SrtState::WaveAHandSent => {
                if now.saturating_duration_since(self.last_hs_sent_at) >= HS_RETRY_INTERVAL
                    && self.hs_attempts < 20
                {
                    self.hs_attempts += 1;
                    self.last_hs_sent_at = now;
                    let pkt = match self.state {
                        SrtState::InductionSent => self.build_induction_packet(now),
                        SrtState::WaveAHandSent => self.build_waveahand_packet(now),
                        SrtState::ConclusionSent => {
                            let is_req = self.cfg.mode == SrtMode::Caller || self.rdv_is_initiator;
                            self.build_conclusion_packet(HandshakeType::Conclusion, is_req, now)?
                        }
                        _ => unreachable!(),
                    };
                    actions.push(SrtAction::SendPacket(pkt));
                }
            }
            SrtState::Connected => {
                // Deliver due TSBPD packets.
                for payload in self.recv_buf.poll_deliver(now) {
                    actions.push(SrtAction::DeliverPayload(payload));
                }

                // Periodic full ACK only when contiguous ACK prefix can advance;
                // always advance `last_full_ack_at` and clear stale unacked counts.
                if now.saturating_duration_since(self.last_full_ack_at) >= FULL_ACK_INTERVAL {
                    let ack_seq = self.recv_buf.next_ack_seq();
                    if ack_seq != self.last_acked_seq {
                        self.last_acked_seq = ack_seq;
                        self.unacked_recv_packets = 0;
                        let ack_id = self.ack_seq_no;
                        self.ack_seq_no = self.ack_seq_no.wrapping_add(1).max(1);
                        if self.inflight_acks.len() >= MAX_INFLIGHT_ACKS {
                            self.inflight_acks.pop_first();
                        }
                        self.inflight_acks.insert(ack_id, now);
                        actions.push(SrtAction::SendPacket(self.make_control(
                            ControlType::Ack,
                            ack_id,
                            now,
                            SrtControlCif::Ack(AckCif {
                                last_ack_seq: ack_seq,
                                rtt_us: Some(self.rtt_us),
                                rtt_var_us: Some(self.rtt_var_us),
                                avail_buf_pkts: Some(self.recv_buf.available_buffer_packets()),
                                pkt_recv_rate_pps: Some(0),
                                est_link_cap_pps: Some(0),
                                recv_rate_bps: Some(0),
                                extra_words: Vec::new(),
                            }),
                        )));
                        self.last_send_at = now;
                    } else {
                        self.unacked_recv_packets = 0;
                    }
                    self.last_full_ack_at = now;
                }

                // Retransmit unconfirmed pre-announced key refresh (`KMREQ`) until matching `KMRSP`,
                // then abort the stale pending key once `MAX_KM_REFRESH_ATTEMPTS` is exhausted.
                if let Some(ref mut pending) = self.pending_km_refresh
                    && now.saturating_duration_since(pending.last_sent_at)
                        >= KM_REFRESH_RETRY_INTERVAL
                {
                    if pending.attempts < MAX_KM_REFRESH_ATTEMPTS {
                        pending.attempts += 1;
                        pending.last_sent_at = now;
                        let km = pending.km_msg.clone();
                        actions.push(SrtAction::SendPacket(self.build_km_req_packet(km, now)));
                        self.last_send_at = now;
                    } else {
                        self.pending_km_refresh = None;
                        if let Some(ctx) = self.crypto.as_mut() {
                            ctx.abort_pending_key();
                        }
                    }
                }

                // Periodic NAK driven by measured RTT.
                let nak_interval = self.nak_interval();
                if self.recv_buf.has_missing()
                    && now.saturating_duration_since(self.last_nak_at) >= nak_interval
                {
                    let entries = self.recv_buf.poll_periodic_naks(now, nak_interval);
                    if !entries.is_empty() {
                        actions.push(SrtAction::SendPacket(self.make_control(
                            ControlType::Nak,
                            0,
                            now,
                            SrtControlCif::Nak(NakCif { entries }),
                        )));
                        self.last_send_at = now;
                    }
                    self.last_nak_at = now;
                }

                // Sender too-late packet drop (`DROPREQ`).
                if self.cfg.tlpktdrop {
                    let max_age = self.tlpktdrop_max_age();
                    if let Some((first_seq, last_seq)) = self.send_buf.expire_too_late(now, max_age)
                    {
                        actions.push(SrtAction::SendPacket(self.make_control(
                            ControlType::DropReq,
                            0,
                            now,
                            SrtControlCif::DropReq(DropReqCif {
                                first_seq,
                                last_seq,
                            }),
                        )));
                        self.last_send_at = now;
                    }
                }

                // Keepalive.
                if now.saturating_duration_since(self.last_send_at) >= KEEPALIVE_INTERVAL {
                    actions.push(SrtAction::SendPacket(self.make_control(
                        ControlType::KeepAlive,
                        0,
                        now,
                        SrtControlCif::KeepAlive,
                    )));
                    self.last_send_at = now;
                }
            }
            SrtState::Init | SrtState::Closed => {}
        }
        Ok(actions)
    }

    /// Bound an ingress admission wait by the existing session lifetime.
    pub fn idle_deadline(&self) -> Instant {
        self.last_recv_at + self.cfg.idle_timeout
    }

    /// Next wake-up deadline for event-loop timers.
    pub fn next_deadline(&self, now: Instant) -> Instant {
        let idle = self.idle_deadline();
        match self.state {
            SrtState::InductionSent | SrtState::ConclusionSent | SrtState::WaveAHandSent => {
                (self.last_hs_sent_at + HS_RETRY_INTERVAL).min(idle)
            }
            SrtState::Connected => {
                let mut d = idle.min(self.last_send_at + KEEPALIVE_INTERVAL);
                if self.has_unacked_recv() {
                    d = d.min(self.last_full_ack_at + FULL_ACK_INTERVAL);
                }
                if let Some(ref pending) = self.pending_km_refresh {
                    d = d.min((pending.last_sent_at + KM_REFRESH_RETRY_INTERVAL).max(now));
                }
                if self.recv_buf.has_missing() {
                    d = d.min(self.last_nak_at + self.nak_interval());
                }
                if self.cfg.tlpktdrop
                    && let Some(oldest) = self.send_buf.oldest_sent_at()
                {
                    d = d.min((oldest + self.tlpktdrop_max_age()).max(now));
                }
                if let Some(tsbpd) = self.recv_buf.next_delivery_deadline() {
                    d = d.min(tsbpd.max(now));
                }
                d
            }
            SrtState::Init | SrtState::Closed => idle,
        }
    }
}
