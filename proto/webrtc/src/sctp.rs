//! Pure Sans-I/O SCTP-over-DTLS + DCEP DataChannel state machine (RFC 8831 / RFC 8832 / RFC 3758).

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    time::{Duration, Instant},
};

use hmac::{Hmac, Mac};
use rand::Rng;
use sha2::Sha256;
use tokio_util::bytes::{Bytes, BytesMut};
use webrtc_formats::{
    dcep::{
        DataChannelOpen, DcepChannelType, DcepMessage, PPID_DCEP, PPID_WEBRTC_BINARY,
        PPID_WEBRTC_BINARY_EMPTY, PPID_WEBRTC_STRING, PPID_WEBRTC_STRING_EMPTY,
    },
    sctp::{
        RedactedCookie, SctpChunk, SctpDataChunk, SctpForwardTsnChunk, SctpForwardTsnStream,
        SctpGapAckBlock, SctpInitChunk, SctpInitParam, SctpPacket, SctpSackChunk,
    },
};
use wire_codec::WireDecode;

use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

type HmacSha256 = Hmac<Sha256>;

pub const DEFAULT_SCTP_PORT: u16 = 5000;
pub const DEFAULT_MAX_MESSAGE_SIZE: u64 = 65_536;
pub const HARD_MAX_MESSAGE_SIZE: u64 = 256 * 1024;
const MAX_CHUNK_USER_DATA: usize = 1024;
const MAX_INFLIGHT_BYTES: usize = 256 * 1024;
const MAX_OOO_CHUNKS: usize = 256;
const MAX_REASSEMBLY_BUFFERS: usize = 16;
const MAX_PENDING_MESSAGES: usize = 32;
const MAX_PENDING_MESSAGE_BYTES: usize = 64 * 1024;
const DEFAULT_RWND: u32 = 131_072;
const DEFAULT_RTO: Duration = Duration::from_millis(200);
const DEFAULT_MAX_STREAMS: u16 = 64;

#[derive(Debug, Clone)]
pub struct SctpConfig {
    pub local_port: u16,
    pub remote_port: u16,
    pub max_message_size: u64,
    pub max_channels: usize,
    pub is_dtls_client: bool,
}

impl SctpConfig {
    pub fn new(local_port: u16, remote_port: u16, is_dtls_client: bool) -> Self {
        Self {
            local_port,
            remote_port,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
            max_channels: 32,
            is_dtls_client,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataChannelPayload {
    Text(String),
    Binary(Bytes),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataChannelMessage {
    pub stream_id: u16,
    pub label: String,
    pub protocol: String,
    pub payload: DataChannelPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataChannelEvent {
    AssociationEstablished,
    ChannelOpened {
        stream_id: u16,
        label: String,
        protocol: String,
    },
    Message(DataChannelMessage),
    ChannelClosed {
        stream_id: u16,
    },
}

#[derive(Debug, Clone)]
struct ChannelState {
    label: String,
    protocol: String,
    channel_type: DcepChannelType,
    reliability_param: u32,
    next_ssn: u16,
    open: bool,
}

#[derive(Debug, Clone)]
struct SentDataChunk {
    chunk: SctpDataChunk,
    sent_at: Instant,
    first_sent_at: Instant,
    retransmits: u32,
    max_retransmits: Option<u32>,
    max_lifetime: Option<Duration>,
}

struct PartialReassembly {
    ppid: u32,
    buf: BytesMut,
    next_tsn: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SctpState {
    Closed,
    CookieWait,
    CookieEchoed,
    Established,
    ShutdownPending,
}

/// Pure Sans-I/O SCTP-over-DTLS + RFC 8832 DCEP DataChannel engine.
pub struct SctpDataChannelEngine {
    cfg: SctpConfig,
    state: SctpState,
    local_tag: u32,
    remote_tag: u32,
    next_tsn: u32,
    peer_cum_tsn: Option<u32>,
    negotiated_outbound_streams: u16,
    negotiated_inbound_streams: u16,
    next_local_stream_id: u16,
    cookie_secret: [u8; 32],
    channels: HashMap<u16, ChannelState>,
    sent_chunks: BTreeMap<u32, SentDataChunk>,
    inflight_bytes: usize,
    ooo_chunks: BTreeMap<u32, SctpDataChunk>,
    reassembly: HashMap<(u16, bool), PartialReassembly>,
    outbound: VecDeque<Bytes>,
    pending_messages: VecDeque<(String, String, DataChannelPayload)>,
    pending_bytes: usize,
    events: VecDeque<DataChannelEvent>,
    pending_sack: bool,
    last_rto_at: Option<Instant>,
}

impl SctpDataChannelEngine {
    pub fn new(mut cfg: SctpConfig) -> Self {
        cfg.max_message_size = cfg.max_message_size.clamp(1, HARD_MAX_MESSAGE_SIZE);
        let mut rng = rand::rng();
        let local_tag = rng.random_range(1..=u32::MAX);
        let initial_tsn = rng.random::<u32>();
        let mut cookie_secret = [0u8; 32];
        rng.fill(&mut cookie_secret);
        Self {
            next_local_stream_id: if cfg.is_dtls_client { 0 } else { 1 },
            cfg,
            state: SctpState::Closed,
            local_tag,
            remote_tag: 0,
            next_tsn: initial_tsn,
            peer_cum_tsn: None,
            negotiated_outbound_streams: DEFAULT_MAX_STREAMS,
            negotiated_inbound_streams: DEFAULT_MAX_STREAMS,
            cookie_secret,
            channels: HashMap::new(),
            sent_chunks: BTreeMap::new(),
            inflight_bytes: 0,
            ooo_chunks: BTreeMap::new(),
            reassembly: HashMap::new(),
            outbound: VecDeque::new(),
            pending_messages: VecDeque::new(),
            pending_bytes: 0,
            events: VecDeque::new(),
            pending_sack: false,
            last_rto_at: None,
        }
    }

    pub fn state(&self) -> SctpState {
        self.state
    }

    pub fn is_established(&self) -> bool {
        self.state == SctpState::Established
    }

    pub fn pop_outgoing(&mut self) -> Option<Bytes> {
        self.outbound.pop_front()
    }

    pub fn pop_event(&mut self) -> Option<DataChannelEvent> {
        self.events.pop_front()
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        match self.state {
            SctpState::CookieWait | SctpState::CookieEchoed => {
                self.last_rto_at.map(|t| t + DEFAULT_RTO)
            }
            SctpState::Established if !self.sent_chunks.is_empty() => self
                .sent_chunks
                .values()
                .map(|s| s.sent_at + DEFAULT_RTO)
                .min(),
            _ => None,
        }
    }

    /// Initiate the 4-way SCTP handshake (`INIT`).
    pub fn connect(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        if self.state != SctpState::Closed {
            return Ok(());
        }
        let init = SctpChunk::Init(SctpInitChunk {
            initiate_tag: self.local_tag,
            a_rwnd: DEFAULT_RWND,
            num_outbound_streams: DEFAULT_MAX_STREAMS,
            num_inbound_streams: DEFAULT_MAX_STREAMS,
            initial_tsn: self.next_tsn,
            params: vec![SctpInitParam::ForwardTsnSupported],
        });
        self.queue_packet(0, vec![init])?;
        self.state = SctpState::CookieWait;
        self.last_rto_at = Some(now);
        Ok(())
    }

    pub fn channel_by_label(&self, label: &str) -> Option<u16> {
        self.channels
            .iter()
            .find(|(_, ch)| ch.open && ch.label == label)
            .map(|(&id, _)| id)
    }

    /// Open a new outbound DataChannel using RFC 8832 even/odd stream parity.
    pub fn open_channel(
        &mut self,
        now: Instant,
        label: &str,
        protocol: &str,
        channel_type: DcepChannelType,
        reliability_parameter: u32,
    ) -> WebRtcProtoResult<u16> {
        if self.state != SctpState::Established {
            return Err(WebRtcProtoError::Sctp(
                "SCTP association not established".into(),
            ));
        }
        if self.channels.len() >= self.cfg.max_channels {
            return Err(WebRtcProtoError::Sctp("channel limit reached".into()));
        }
        let sid = self.next_local_stream_id;
        if sid >= self.negotiated_outbound_streams {
            return Err(WebRtcProtoError::Sctp(
                "outbound stream IDs exhausted".into(),
            ));
        }
        self.next_local_stream_id = sid.saturating_add(2);
        let open_msg = DcepMessage::Open(DataChannelOpen {
            channel_type,
            priority: 256,
            reliability_parameter,
            label: label.to_owned(),
            protocol: protocol.to_owned(),
        });
        let bytes = open_msg
            .encode_to_bytes()
            .map_err(|e| WebRtcProtoError::Sctp(e.to_string()))?;
        self.channels.insert(
            sid,
            ChannelState {
                label: label.to_owned(),
                protocol: protocol.to_owned(),
                channel_type,
                reliability_param: reliability_parameter,
                next_ssn: 0,
                open: true,
            },
        );
        self.enqueue_data(now, sid, PPID_DCEP, bytes, false, None, None)?;
        self.events.push_back(DataChannelEvent::ChannelOpened {
            stream_id: sid,
            label: label.to_owned(),
            protocol: protocol.to_owned(),
        });
        Ok(sid)
    }

    pub fn send_text(&mut self, now: Instant, stream_id: u16, text: &str) -> WebRtcProtoResult<()> {
        let (ppid, data) = if text.is_empty() {
            (PPID_WEBRTC_STRING_EMPTY, Bytes::from_static(&[0]))
        } else {
            (PPID_WEBRTC_STRING, Bytes::copy_from_slice(text.as_bytes()))
        };
        self.send_user_data(now, stream_id, ppid, data)
    }

    pub fn send_binary(
        &mut self,
        now: Instant,
        stream_id: u16,
        data: Bytes,
    ) -> WebRtcProtoResult<()> {
        let (ppid, data) = if data.is_empty() {
            (PPID_WEBRTC_BINARY_EMPTY, Bytes::from_static(&[0]))
        } else {
            (PPID_WEBRTC_BINARY, data)
        };
        self.send_user_data(now, stream_id, ppid, data)
    }

    /// Send immediately if established, or buffer within bounded limits during SCTP handshake.
    pub fn send_or_queue(
        &mut self,
        now: Instant,
        label: &str,
        protocol: &str,
        payload: DataChannelPayload,
    ) -> WebRtcProtoResult<bool> {
        if self.is_established() {
            let sid = match self.channel_by_label(label) {
                Some(id) => id,
                None => self.open_channel(now, label, protocol, DcepChannelType::Reliable, 0)?,
            };
            match payload {
                DataChannelPayload::Text(s) => self.send_text(now, sid, &s)?,
                DataChannelPayload::Binary(b) => self.send_binary(now, sid, b)?,
            }
            return Ok(true);
        }
        if self.state == SctpState::ShutdownPending {
            return Ok(false);
        }
        let len = match &payload {
            DataChannelPayload::Text(s) => s.len(),
            DataChannelPayload::Binary(b) => b.len(),
        };
        if len as u64 > self.cfg.max_message_size
            || self.pending_messages.len() >= MAX_PENDING_MESSAGES
            || self.pending_bytes.saturating_add(len) > MAX_PENDING_MESSAGE_BYTES
        {
            return Ok(false);
        }
        self.pending_bytes = self.pending_bytes.saturating_add(len);
        self.pending_messages
            .push_back((label.to_owned(), protocol.to_owned(), payload));
        Ok(true)
    }

    fn flush_pending(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        while let Some((label, protocol, payload)) = self.pending_messages.pop_front() {
            let len = match &payload {
                DataChannelPayload::Text(s) => s.len(),
                DataChannelPayload::Binary(b) => b.len(),
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(len);
            let sid = match self.channel_by_label(&label) {
                Some(id) => id,
                None => self.open_channel(now, &label, &protocol, DcepChannelType::Reliable, 0)?,
            };
            match payload {
                DataChannelPayload::Text(s) => self.send_text(now, sid, &s)?,
                DataChannelPayload::Binary(b) => self.send_binary(now, sid, b)?,
            }
        }
        Ok(())
    }

    fn send_user_data(
        &mut self,
        now: Instant,
        stream_id: u16,
        ppid: u32,
        data: Bytes,
    ) -> WebRtcProtoResult<()> {
        if self.state != SctpState::Established {
            return Err(WebRtcProtoError::Sctp(
                "SCTP association not established".into(),
            ));
        }
        if data.len() as u64 > self.cfg.max_message_size {
            return Err(WebRtcProtoError::Sctp(
                "DataChannel message exceeds max-message-size".into(),
            ));
        }
        let ch = self
            .channels
            .get(&stream_id)
            .ok_or_else(|| WebRtcProtoError::Sctp("unknown DataChannel stream ID".into()))?;
        let unordered = ch.channel_type.is_unordered();
        let (max_retx, max_life) = match ch.channel_type {
            DcepChannelType::PartialReliableRexmit
            | DcepChannelType::PartialReliableRexmitUnordered => (Some(ch.reliability_param), None),
            DcepChannelType::PartialReliableTimed
            | DcepChannelType::PartialReliableTimedUnordered => (
                None,
                Some(Duration::from_millis(u64::from(ch.reliability_param))),
            ),
            _ => (None, None),
        };
        self.enqueue_data(now, stream_id, ppid, data, unordered, max_retx, max_life)
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_data(
        &mut self,
        now: Instant,
        stream_id: u16,
        ppid: u32,
        data: Bytes,
        unordered: bool,
        max_retransmits: Option<u32>,
        max_lifetime: Option<Duration>,
    ) -> WebRtcProtoResult<()> {
        if self.inflight_bytes.saturating_add(data.len()) > MAX_INFLIGHT_BYTES {
            return Err(WebRtcProtoError::Sctp(
                "SCTP inflight send buffer full".into(),
            ));
        }
        let ssn = if unordered {
            0
        } else {
            let ch = self
                .channels
                .get_mut(&stream_id)
                .ok_or_else(|| WebRtcProtoError::Sctp("channel missing".into()))?;
            let s = ch.next_ssn;
            ch.next_ssn = s.wrapping_add(1);
            s
        };
        let total = data.len().max(1);
        let num_frags = total.div_ceil(MAX_CHUNK_USER_DATA);
        for i in 0..num_frags {
            let start = i * MAX_CHUNK_USER_DATA;
            let end = (start + MAX_CHUNK_USER_DATA).min(data.len());
            let slice = data.slice(start..end);
            let tsn = self.next_tsn;
            self.next_tsn = tsn.wrapping_add(1);
            let chunk = SctpDataChunk {
                unordered,
                beginning: i == 0,
                ending: i + 1 == num_frags,
                tsn,
                stream_id,
                stream_seq: ssn,
                ppid,
                user_data: slice,
            };
            self.inflight_bytes = self.inflight_bytes.saturating_add(chunk.user_data.len());
            self.sent_chunks.insert(
                tsn,
                SentDataChunk {
                    chunk: chunk.clone(),
                    sent_at: now,
                    first_sent_at: now,
                    retransmits: 0,
                    max_retransmits,
                    max_lifetime,
                },
            );
            self.queue_packet(self.remote_tag, vec![SctpChunk::Data(chunk)])?;
        }
        Ok(())
    }

    pub fn handle_timeout(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        match self.state {
            SctpState::CookieWait if self.last_rto_at.is_some_and(|t| now >= t + DEFAULT_RTO) => {
                let init = SctpChunk::Init(SctpInitChunk {
                    initiate_tag: self.local_tag,
                    a_rwnd: DEFAULT_RWND,
                    num_outbound_streams: DEFAULT_MAX_STREAMS,
                    num_inbound_streams: DEFAULT_MAX_STREAMS,
                    initial_tsn: self.next_tsn,
                    params: vec![SctpInitParam::ForwardTsnSupported],
                });
                self.queue_packet(0, vec![init])?;
                self.last_rto_at = Some(now);
            }
            SctpState::Established => {
                let mut retransmit = Vec::new();
                let mut abandoned = Vec::new();
                for (&tsn, sent) in &mut self.sent_chunks {
                    if now.saturating_duration_since(sent.sent_at) < DEFAULT_RTO {
                        continue;
                    }
                    let life_expired = sent
                        .max_lifetime
                        .is_some_and(|d| now.saturating_duration_since(sent.first_sent_at) >= d);
                    let retx_expired = sent.max_retransmits.is_some_and(|m| sent.retransmits >= m);
                    if life_expired || retx_expired {
                        abandoned.push((tsn, sent.chunk.stream_id, sent.chunk.stream_seq));
                    } else {
                        sent.retransmits += 1;
                        sent.sent_at = now;
                        retransmit.push(sent.chunk.clone());
                    }
                }
                if !abandoned.is_empty() {
                    let mut new_cum = 0u32;
                    let mut streams = Vec::new();
                    for (tsn, sid, ssn) in abandoned {
                        if let Some(removed) = self.sent_chunks.remove(&tsn) {
                            self.inflight_bytes = self
                                .inflight_bytes
                                .saturating_sub(removed.chunk.user_data.len());
                        }
                        new_cum = tsn;
                        streams.push(SctpForwardTsnStream {
                            stream_id: sid,
                            stream_seq: ssn,
                        });
                    }
                    self.queue_packet(
                        self.remote_tag,
                        vec![SctpChunk::ForwardTsn(SctpForwardTsnChunk {
                            new_cum_tsn: new_cum,
                            streams,
                        })],
                    )?;
                }
                for chunk in retransmit {
                    self.queue_packet(self.remote_tag, vec![SctpChunk::Data(chunk)])?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn handle_packet(&mut self, now: Instant, raw: &[u8]) -> WebRtcProtoResult<()> {
        if !SctpPacket::verify_checksum(raw) {
            return Err(WebRtcProtoError::Sctp(
                "SCTP CRC-32C checksum mismatch".into(),
            ));
        }
        let pkt = SctpPacket::decode_exact(Bytes::copy_from_slice(raw))
            .map_err(|e| WebRtcProtoError::Sctp(e.to_string()))?;
        for chunk in pkt.chunks {
            self.handle_chunk(now, pkt.verification_tag, chunk)?;
        }
        if self.pending_sack && self.state == SctpState::Established {
            self.pending_sack = false;
            self.emit_sack()?;
        }
        Ok(())
    }

    fn sign_cookie(&self, peer_tag: u32, peer_tsn: u32, out_s: u16, in_s: u16) -> Bytes {
        let mut payload = [0u8; 44];
        payload[0..4].copy_from_slice(&peer_tag.to_be_bytes());
        payload[4..8].copy_from_slice(&peer_tsn.to_be_bytes());
        payload[8..10].copy_from_slice(&out_s.to_be_bytes());
        payload[10..12].copy_from_slice(&in_s.to_be_bytes());
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.cookie_secret).expect("HMAC key");
        mac.update(&payload[..12]);
        payload[12..44].copy_from_slice(&mac.finalize().into_bytes());
        Bytes::copy_from_slice(&payload)
    }

    fn verify_cookie(&self, cookie: &[u8]) -> Option<(u32, u32, u16, u16)> {
        if cookie.len() != 44 {
            return None;
        }
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.cookie_secret).ok()?;
        mac.update(&cookie[..12]);
        mac.verify_slice(&cookie[12..44]).ok()?;
        Some((
            u32::from_be_bytes([cookie[0], cookie[1], cookie[2], cookie[3]]),
            u32::from_be_bytes([cookie[4], cookie[5], cookie[6], cookie[7]]),
            u16::from_be_bytes([cookie[8], cookie[9]]),
            u16::from_be_bytes([cookie[10], cookie[11]]),
        ))
    }

    fn handle_chunk(
        &mut self,
        now: Instant,
        _vtag: u32,
        chunk: SctpChunk,
    ) -> WebRtcProtoResult<()> {
        match chunk {
            SctpChunk::Init(init) => {
                let out_s = init.num_inbound_streams.min(DEFAULT_MAX_STREAMS);
                let in_s = init.num_outbound_streams.min(DEFAULT_MAX_STREAMS);
                let cookie = self.sign_cookie(init.initiate_tag, init.initial_tsn, out_s, in_s);
                let ack = SctpChunk::InitAck(SctpInitChunk {
                    initiate_tag: self.local_tag,
                    a_rwnd: DEFAULT_RWND,
                    num_outbound_streams: out_s,
                    num_inbound_streams: in_s,
                    initial_tsn: self.next_tsn,
                    params: vec![
                        SctpInitParam::StateCookie(RedactedCookie(cookie)),
                        SctpInitParam::ForwardTsnSupported,
                    ],
                });
                self.queue_packet(init.initiate_tag, vec![ack])?;
            }
            SctpChunk::InitAck(init_ack) => {
                if self.state != SctpState::CookieWait {
                    return Ok(());
                }
                let Some(cookie) = init_ack.params.into_iter().find_map(|p| match p {
                    SctpInitParam::StateCookie(c) => Some(c),
                    _ => None,
                }) else {
                    return Err(WebRtcProtoError::Sctp(
                        "INIT-ACK missing State Cookie".into(),
                    ));
                };
                self.remote_tag = init_ack.initiate_tag;
                self.peer_cum_tsn = Some(init_ack.initial_tsn.wrapping_sub(1));
                self.negotiated_outbound_streams =
                    init_ack.num_inbound_streams.min(DEFAULT_MAX_STREAMS);
                self.negotiated_inbound_streams =
                    init_ack.num_outbound_streams.min(DEFAULT_MAX_STREAMS);
                self.queue_packet(self.remote_tag, vec![SctpChunk::CookieEcho(cookie)])?;
                self.state = SctpState::CookieEchoed;
                self.last_rto_at = Some(now);
            }
            SctpChunk::CookieEcho(cookie) => {
                let Some((peer_tag, peer_tsn, out_s, in_s)) = self.verify_cookie(&cookie.0) else {
                    return Err(WebRtcProtoError::Sctp("invalid SCTP state cookie".into()));
                };
                self.remote_tag = peer_tag;
                self.peer_cum_tsn = Some(peer_tsn.wrapping_sub(1));
                self.negotiated_outbound_streams = out_s;
                self.negotiated_inbound_streams = in_s;
                self.queue_packet(self.remote_tag, vec![SctpChunk::CookieAck])?;
                if self.state != SctpState::Established {
                    self.state = SctpState::Established;
                    self.events
                        .push_back(DataChannelEvent::AssociationEstablished);
                    self.flush_pending(now)?;
                }
            }
            SctpChunk::CookieAck => {
                if self.state == SctpState::CookieEchoed {
                    self.state = SctpState::Established;
                    self.events
                        .push_back(DataChannelEvent::AssociationEstablished);
                    self.flush_pending(now)?;
                }
            }
            SctpChunk::Heartbeat(body) => {
                self.queue_packet(self.remote_tag, vec![SctpChunk::HeartbeatAck(body)])?;
            }
            SctpChunk::HeartbeatAck(_) => {}
            SctpChunk::Shutdown { .. } => {
                self.state = SctpState::Closed;
                self.queue_packet(self.remote_tag, vec![SctpChunk::ShutdownAck])?;
            }
            SctpChunk::ShutdownAck | SctpChunk::Abort(_) => {
                self.state = SctpState::Closed;
            }
            SctpChunk::Sack(sack) => self.on_sack(sack),
            SctpChunk::ForwardTsn(fwd) => self.on_forward_tsn(fwd),
            SctpChunk::Data(data) => {
                if self.state != SctpState::Established {
                    return Ok(());
                }
                if data.stream_id >= self.negotiated_inbound_streams {
                    return Err(WebRtcProtoError::Sctp(
                        "invalid inbound SCTP stream ID".into(),
                    ));
                }
                self.on_data_chunk(now, data)?;
            }
            SctpChunk::Error(_) | SctpChunk::Reconfig(_) | SctpChunk::Unknown { .. } => {}
        }
        Ok(())
    }

    fn on_sack(&mut self, sack: SctpSackChunk) {
        let cum = sack.cum_tsn_ack;
        let to_remove: Vec<u32> = self
            .sent_chunks
            .keys()
            .copied()
            .filter(|&tsn| tsn_le(tsn, cum))
            .collect();
        for tsn in to_remove {
            if let Some(removed) = self.sent_chunks.remove(&tsn) {
                self.inflight_bytes = self
                    .inflight_bytes
                    .saturating_sub(removed.chunk.user_data.len());
            }
        }
        for block in sack.gap_ack_blocks {
            let mut off = block.start_offset;
            while off <= block.end_offset {
                let tsn = cum.wrapping_add(u32::from(off));
                if let Some(removed) = self.sent_chunks.remove(&tsn) {
                    self.inflight_bytes = self
                        .inflight_bytes
                        .saturating_sub(removed.chunk.user_data.len());
                }
                if off == u16::MAX {
                    break;
                }
                off += 1;
            }
        }
    }

    fn on_forward_tsn(&mut self, fwd: SctpForwardTsnChunk) {
        let cur = self.peer_cum_tsn.unwrap_or(fwd.new_cum_tsn);
        if tsn_lt(cur, fwd.new_cum_tsn) {
            self.peer_cum_tsn = Some(fwd.new_cum_tsn);
            self.ooo_chunks
                .retain(|&tsn, _| tsn_lt(fwd.new_cum_tsn, tsn));
            self.reassembly
                .retain(|_, state| tsn_lt(fwd.new_cum_tsn, state.next_tsn));
            self.pending_sack = true;
        }
    }

    fn on_data_chunk(&mut self, now: Instant, data: SctpDataChunk) -> WebRtcProtoResult<()> {
        let expected = self
            .peer_cum_tsn
            .map(|c| c.wrapping_add(1))
            .unwrap_or(data.tsn);
        self.pending_sack = true;
        if tsn_lt(data.tsn, expected) {
            return Ok(());
        }
        if data.tsn == expected {
            self.peer_cum_tsn = Some(data.tsn);
            self.deliver_ordered_chunk(now, data)?;
            loop {
                let next = self.peer_cum_tsn.unwrap().wrapping_add(1);
                let Some(queued) = self.ooo_chunks.remove(&next) else {
                    break;
                };
                self.peer_cum_tsn = Some(next);
                self.deliver_ordered_chunk(now, queued)?;
            }
        } else {
            if self.ooo_chunks.len() >= MAX_OOO_CHUNKS {
                return Err(WebRtcProtoError::Sctp(
                    "SCTP out-of-order queue full".into(),
                ));
            }
            self.ooo_chunks.entry(data.tsn).or_insert(data);
        }
        Ok(())
    }

    fn deliver_ordered_chunk(
        &mut self,
        now: Instant,
        data: SctpDataChunk,
    ) -> WebRtcProtoResult<()> {
        let key = (data.stream_id, data.unordered);
        let (ppid, payload) = if data.beginning && data.ending {
            if data.user_data.len() as u64 > self.cfg.max_message_size {
                return Err(WebRtcProtoError::Sctp(
                    "SCTP message exceeds max-message-size".into(),
                ));
            }
            (data.ppid, data.user_data)
        } else if data.beginning {
            if self.reassembly.len() >= MAX_REASSEMBLY_BUFFERS {
                return Err(WebRtcProtoError::Sctp(
                    "SCTP reassembly buffer limit reached".into(),
                ));
            }
            if data.user_data.len() as u64 > self.cfg.max_message_size {
                return Err(WebRtcProtoError::Sctp(
                    "SCTP message exceeds max-message-size".into(),
                ));
            }
            let mut buf = BytesMut::with_capacity(data.user_data.len());
            buf.extend_from_slice(&data.user_data);
            self.reassembly.insert(
                key,
                PartialReassembly {
                    ppid: data.ppid,
                    buf,
                    next_tsn: data.tsn.wrapping_add(1),
                },
            );
            return Ok(());
        } else {
            let Some(part) = self.reassembly.get_mut(&key) else {
                return Err(WebRtcProtoError::Sctp(
                    "unexpected SCTP continuation chunk".into(),
                ));
            };
            if part.buf.len().saturating_add(data.user_data.len()) as u64
                > self.cfg.max_message_size
            {
                self.reassembly.remove(&key);
                return Err(WebRtcProtoError::Sctp(
                    "reassembled SCTP message exceeds limit".into(),
                ));
            }
            part.buf.extend_from_slice(&data.user_data);
            part.next_tsn = data.tsn.wrapping_add(1);
            if !data.ending {
                return Ok(());
            }
            let done = self.reassembly.remove(&key).expect("checked above");
            (done.ppid, done.buf.freeze())
        };

        match ppid {
            PPID_DCEP => {
                let msg = DcepMessage::decode_exact(payload)
                    .map_err(|e| WebRtcProtoError::Sctp(e.to_string()))?;
                match msg {
                    DcepMessage::Open(open) => {
                        self.channels.insert(
                            data.stream_id,
                            ChannelState {
                                label: open.label.clone(),
                                protocol: open.protocol.clone(),
                                channel_type: open.channel_type,
                                reliability_param: open.reliability_parameter,
                                next_ssn: 0,
                                open: true,
                            },
                        );
                        let ack = DcepMessage::Ack
                            .encode_to_bytes()
                            .map_err(|e| WebRtcProtoError::Sctp(e.to_string()))?;
                        self.enqueue_data(now, data.stream_id, PPID_DCEP, ack, false, None, None)?;
                        self.events.push_back(DataChannelEvent::ChannelOpened {
                            stream_id: data.stream_id,
                            label: open.label,
                            protocol: open.protocol,
                        });
                    }
                    DcepMessage::Ack => {}
                }
            }
            PPID_WEBRTC_STRING | PPID_WEBRTC_STRING_EMPTY => {
                let text = if ppid == PPID_WEBRTC_STRING_EMPTY {
                    String::new()
                } else {
                    String::from_utf8(payload.to_vec()).map_err(|_| {
                        WebRtcProtoError::Sctp("invalid UTF-8 DataChannel string".into())
                    })?
                };
                let (label, protocol) = self
                    .channels
                    .get(&data.stream_id)
                    .map(|c| (c.label.clone(), c.protocol.clone()))
                    .unwrap_or_default();
                self.events
                    .push_back(DataChannelEvent::Message(DataChannelMessage {
                        stream_id: data.stream_id,
                        label,
                        protocol,
                        payload: DataChannelPayload::Text(text),
                    }));
            }
            PPID_WEBRTC_BINARY | PPID_WEBRTC_BINARY_EMPTY => {
                let bin = if ppid == PPID_WEBRTC_BINARY_EMPTY {
                    Bytes::new()
                } else {
                    payload
                };
                let (label, protocol) = self
                    .channels
                    .get(&data.stream_id)
                    .map(|c| (c.label.clone(), c.protocol.clone()))
                    .unwrap_or_default();
                self.events
                    .push_back(DataChannelEvent::Message(DataChannelMessage {
                        stream_id: data.stream_id,
                        label,
                        protocol,
                        payload: DataChannelPayload::Binary(bin),
                    }));
            }
            _ => {}
        }
        Ok(())
    }

    fn emit_sack(&mut self) -> WebRtcProtoResult<()> {
        let Some(cum) = self.peer_cum_tsn else {
            return Ok(());
        };
        let mut gap_ack_blocks = Vec::new();
        let mut range: Option<(u16, u16)> = None;
        for &tsn in self.ooo_chunks.keys() {
            let diff = tsn.wrapping_sub(cum);
            if diff == 0 || diff > u32::from(u16::MAX) {
                continue;
            }
            let off = diff as u16;
            match range {
                None => range = Some((off, off)),
                Some((s, e)) if off == e.saturating_add(1) => range = Some((s, off)),
                Some((s, e)) => {
                    gap_ack_blocks.push(SctpGapAckBlock {
                        start_offset: s,
                        end_offset: e,
                    });
                    range = Some((off, off));
                }
            }
        }
        if let Some((s, e)) = range {
            gap_ack_blocks.push(SctpGapAckBlock {
                start_offset: s,
                end_offset: e,
            });
        }
        self.queue_packet(
            self.remote_tag,
            vec![SctpChunk::Sack(SctpSackChunk {
                cum_tsn_ack: cum,
                a_rwnd: DEFAULT_RWND,
                gap_ack_blocks,
                dup_tsns: Vec::new(),
            })],
        )
    }

    fn queue_packet(&mut self, vtag: u32, chunks: Vec<SctpChunk>) -> WebRtcProtoResult<()> {
        let pkt = SctpPacket {
            src_port: self.cfg.local_port,
            dst_port: self.cfg.remote_port,
            verification_tag: vtag,
            checksum: 0,
            chunks,
        };
        let raw = pkt
            .encode_with_checksum()
            .map_err(|e| WebRtcProtoError::Sctp(e.to_string()))?;
        self.outbound.push_back(raw);
        Ok(())
    }
}

#[inline]
fn tsn_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
fn tsn_le(a: u32, b: u32) -> bool {
    a == b || tsn_lt(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sctp_dcep_handshake_fragmentation_sack_and_forward_tsn() {
        let t0 = Instant::now();
        let mut client = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, true));
        let mut server = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, false));

        client.connect(t0).unwrap();
        let pump = |a: &mut SctpDataChannelEngine, b: &mut SctpDataChannelEngine, now: Instant| {
            let mut moved = false;
            while let Some(pkt) = a.pop_outgoing() {
                b.handle_packet(now, &pkt).unwrap();
                moved = true;
            }
            moved
        };
        for _ in 0..8 {
            if !pump(&mut client, &mut server, t0) && !pump(&mut server, &mut client, t0) {
                break;
            }
        }
        assert!(client.is_established() && server.is_established());

        // Client opens even stream 0; server opens odd stream 1.
        let c_sid = client
            .open_channel(t0, "meta", "json", DcepChannelType::Reliable, 0)
            .unwrap();
        assert_eq!(c_sid % 2, 0);
        let s_sid = server
            .open_channel(
                t0,
                "ctrl",
                "json",
                DcepChannelType::PartialReliableRexmit,
                0,
            )
            .unwrap();
        assert_eq!(s_sid % 2, 1);
        for _ in 0..6 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }

        // Send multi-fragment message > 1024 bytes.
        let big = "x".repeat(2500);
        client.send_text(t0, c_sid, &big).unwrap();
        // Drop first fragment, deliver rest, expect SACK, then RTO retransmit!
        let f0 = client.pop_outgoing().unwrap();
        while let Some(pkt) = client.pop_outgoing() {
            server.handle_packet(t0, &pkt).unwrap();
        }
        pump(&mut server, &mut client, t0);
        // Re-deliver dropped f0 (or trigger timeout retransmit).
        let _ = f0;
        let t1 = t0 + DEFAULT_RTO + Duration::from_millis(10);
        client.handle_timeout(t1).unwrap();
        for _ in 0..6 {
            pump(&mut client, &mut server, t1);
            pump(&mut server, &mut client, t1);
        }
        let mut got_big = false;
        while let Some(ev) = server.pop_event() {
            if let DataChannelEvent::Message(msg) = ev
                && let DataChannelPayload::Text(txt) = msg.payload
            {
                assert_eq!(txt, big);
                got_big = true;
            }
        }
        assert!(got_big, "expected reassembled multi-fragment message");

        // Partial-reliable `max_retransmits=0` emits FORWARD-TSN on timeout instead of retransmitting.
        server.send_text(t1, s_sid, "ephemeral").unwrap();
        let _dropped = server.pop_outgoing().unwrap();
        let t2 = t1 + DEFAULT_RTO + Duration::from_millis(10);
        server.handle_timeout(t2).unwrap();
        let fwd_pkt = server.pop_outgoing().unwrap();
        let parsed = SctpPacket::decode_exact(fwd_pkt).unwrap();
        assert!(matches!(
            parsed.chunks.as_slice(),
            [SctpChunk::ForwardTsn(_)]
        ));
    }
}
