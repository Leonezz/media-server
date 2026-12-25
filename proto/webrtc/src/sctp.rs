//! Pure Sans-I/O SCTP-over-DTLS + DCEP DataChannel state machine (RFC 8831 / RFC 8832 / RFC 3758).

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use hmac::{Hmac, Mac};
use rand::Rng;
use sha2::Sha256;
use thiserror::Error;
use tokio_util::bytes::{Bytes, BytesMut};
use webrtc_formats::{
    dcep::{
        DataChannelOpen, DcepChannelType, DcepError, DcepMessage, PPID_DCEP, PPID_WEBRTC_BINARY,
        PPID_WEBRTC_BINARY_EMPTY, PPID_WEBRTC_STRING, PPID_WEBRTC_STRING_EMPTY,
    },
    sctp::{
        RedactedCookie, SctpChunk, SctpDataChunk, SctpError as SctpFormatError,
        SctpForwardTsnChunk, SctpForwardTsnStream, SctpGapAckBlock, SctpInitChunk, SctpInitParam,
        SctpPacket, SctpSackChunk,
    },
};
use wire_codec::WireDecode;

use crate::errors::WebRtcProtoResult;

type HmacSha256 = Hmac<Sha256>;

pub const DEFAULT_SCTP_PORT: u16 = 5000;
pub const DEFAULT_MAX_MESSAGE_SIZE: u64 = 65_536;
pub const HARD_MAX_MESSAGE_SIZE: u64 = 256 * 1024;
const MAX_CHUNK_USER_DATA: usize = 1024;
const MAX_INFLIGHT_BYTES: usize = 256 * 1024;
const MAX_OOO_CHUNKS: usize = 256;
const MAX_OOO_BYTES: usize = 256 * 1024;
const MAX_REASSEMBLY_BUFFERS: usize = 16;
const STALLED_REASSEMBLY_AGE: Duration = Duration::from_secs(10);
const MAX_PENDING_MESSAGES: usize = 32;
const MAX_PENDING_MESSAGE_BYTES: usize = 64 * 1024;
const DEFAULT_RWND: u32 = 131_072;
const DEFAULT_RTO: Duration = Duration::from_millis(200);
const MAX_RTO: Duration = Duration::from_secs(4);
const MAX_RETRANSMITS: u32 = 8;
const DEFAULT_MAX_STREAMS: u16 = 64;
const INITIAL_CWND: usize = MAX_CHUNK_USER_DATA * 4;

/// Typed SCTP/DCEP protocol and state-machine errors preserving lower-level error sources.
#[derive(Debug, Error)]
pub enum SctpError {
    #[error("SCTP wire error: {0}")]
    Format(#[from] SctpFormatError),
    #[error("DCEP wire error: {0}")]
    Dcep(#[from] DcepError),
    #[error("SCTP CRC-32C checksum mismatch")]
    ChecksumMismatch,
    #[error("SCTP port mismatch")]
    PortMismatch,
    #[error("SCTP verification tag mismatch")]
    InvalidVerificationTag,
    #[error("SCTP INIT chunk must be alone with verification tag 0")]
    InvalidInitPacket,
    #[error("SCTP association not established")]
    NotEstablished,
    #[error("DataChannel limit reached")]
    ChannelLimitReached,
    #[error("outbound SCTP stream IDs exhausted")]
    StreamsExhausted,
    #[error("invalid inbound SCTP stream ID")]
    InvalidStreamId,
    #[error("invalid peer DataChannel stream parity")]
    InvalidStreamParity,
    #[error("DataChannel stream is already open")]
    StreamAlreadyOpen,
    #[error("unknown DataChannel stream ID")]
    UnknownStream,
    #[error("DataChannel message exceeds max-message-size")]
    MessageTooLarge,
    #[error("SCTP inflight send buffer full")]
    InflightBufferFull,
    #[error("SCTP out-of-order queue full")]
    OutOfOrderQueueFull,
    #[error("SCTP reassembly buffer limit reached")]
    ReassemblyLimit,
    #[error("unexpected SCTP continuation chunk")]
    UnexpectedContinuation,
    #[error("invalid SCTP state cookie")]
    InvalidStateCookie,
    #[error("INIT-ACK missing State Cookie")]
    MissingStateCookie,
    #[error("invalid UTF-8 DataChannel string")]
    InvalidUtf8,
    #[error("SCTP maximum retransmission attempts exceeded")]
    MaxRetriesExceeded,
}

#[inline]
fn rto_for_attempt(attempt: u32) -> Duration {
    DEFAULT_RTO
        .saturating_mul(1u32 << attempt.min(5))
        .min(MAX_RTO)
}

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
    msg_id: u64,
    chunk: SctpDataChunk,
    sent_at: Instant,
    first_sent_at: Instant,
    retransmits: u32,
    max_retransmits: Option<u32>,
    max_lifetime: Option<Duration>,
    gap_acked: bool,
    abandoned: bool,
}

struct PartialReassembly {
    ppid: u32,
    stream_seq: u16,
    buf: BytesMut,
    next_tsn: u32,
    started_at: Instant,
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
    cum_tsn_ack_point: u32,
    advanced_peer_ack_point: u32,
    peer_cum_tsn: Option<u32>,
    negotiated_outbound_streams: u16,
    negotiated_inbound_streams: u16,
    next_local_stream_id: u16,
    next_msg_id: u64,
    peer_rwnd: u32,
    cwnd: usize,
    cookie_secret: [u8; 32],
    pending_cookie: Option<RedactedCookie>,
    init_retries: u32,
    channels: HashMap<u16, ChannelState>,
    sent_chunks: HashMap<u32, SentDataChunk>,
    inflight_bytes: usize,
    ooo_chunks: HashMap<u32, SctpDataChunk>,
    ooo_bytes: usize,
    reassembly: HashMap<(u16, bool), PartialReassembly>,
    skipped_tails: HashSet<(u16, bool)>,
    outbound: VecDeque<Bytes>,
    pending_messages: VecDeque<(String, String, DataChannelPayload)>,
    pending_bytes: usize,
    events: VecDeque<DataChannelEvent>,
    pending_sack: bool,
    last_rto_at: Option<Instant>,
}

impl SctpDataChannelEngine {
    pub fn new(mut cfg: SctpConfig) -> Self {
        // RFC 8841 §6 allows 0 meaning unlimited, bounded locally by HARD_MAX_MESSAGE_SIZE.
        cfg.max_message_size = if cfg.max_message_size == 0 {
            HARD_MAX_MESSAGE_SIZE
        } else {
            cfg.max_message_size.clamp(1, HARD_MAX_MESSAGE_SIZE)
        };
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
            cum_tsn_ack_point: initial_tsn.wrapping_sub(1),
            advanced_peer_ack_point: initial_tsn.wrapping_sub(1),
            peer_cum_tsn: None,
            negotiated_outbound_streams: DEFAULT_MAX_STREAMS,
            negotiated_inbound_streams: DEFAULT_MAX_STREAMS,
            next_msg_id: 1,
            peer_rwnd: DEFAULT_RWND,
            cwnd: INITIAL_CWND,
            cookie_secret,
            pending_cookie: None,
            init_retries: 0,
            channels: HashMap::new(),
            sent_chunks: HashMap::new(),
            inflight_bytes: 0,
            ooo_chunks: HashMap::new(),
            ooo_bytes: 0,
            reassembly: HashMap::new(),
            skipped_tails: HashSet::new(),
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

    pub fn has_pending_outbound(&self) -> bool {
        !self.outbound.is_empty()
    }

    pub fn pop_outgoing(&mut self) -> Option<Bytes> {
        self.outbound.pop_front()
    }

    pub fn pop_event(&mut self) -> Option<DataChannelEvent> {
        self.events.pop_front()
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        match self.state {
            SctpState::CookieWait | SctpState::CookieEchoed => self
                .last_rto_at
                .map(|t| t + rto_for_attempt(self.init_retries)),
            SctpState::Established if !self.sent_chunks.is_empty() => self
                .sent_chunks
                .values()
                .filter(|s| !s.gap_acked && !s.abandoned)
                .map(|s| s.sent_at + rto_for_attempt(s.retransmits))
                .min(),
            _ => None,
        }
    }

    fn send_budget(&self) -> usize {
        MAX_INFLIGHT_BYTES
            .min(self.peer_rwnd as usize)
            .min(self.cwnd.max(MAX_CHUNK_USER_DATA))
    }

    fn abort_local(&mut self) {
        self.state = SctpState::Closed;
        self.pending_cookie = None;
        self.last_rto_at = None;
        self.init_retries = 0;
        self.sent_chunks.clear();
        self.inflight_bytes = 0;
        self.ooo_chunks.clear();
        self.ooo_bytes = 0;
        self.reassembly.clear();
        self.skipped_tails.clear();
        self.pending_messages.clear();
        self.pending_bytes = 0;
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
        self.init_retries = 0;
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
            return Err(SctpError::NotEstablished.into());
        }
        if self.channels.len() >= self.cfg.max_channels {
            return Err(SctpError::ChannelLimitReached.into());
        }
        let sid = self.next_local_stream_id;
        if sid >= self.negotiated_outbound_streams {
            return Err(SctpError::StreamsExhausted.into());
        }
        self.next_local_stream_id = sid.saturating_add(2);
        let open_msg = DcepMessage::Open(DataChannelOpen {
            channel_type,
            priority: 256,
            reliability_parameter,
            label: label.to_owned(),
            protocol: protocol.to_owned(),
        });
        let bytes = open_msg.encode_to_bytes().map_err(SctpError::from)?;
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
            return Err(SctpError::NotEstablished.into());
        }
        if data.len() as u64 > self.cfg.max_message_size {
            return Err(SctpError::MessageTooLarge.into());
        }
        let ch = self
            .channels
            .get(&stream_id)
            .filter(|c| c.open)
            .ok_or(SctpError::UnknownStream)?;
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
        let budget = self.send_budget();
        if self.inflight_bytes.saturating_add(data.len()) > budget {
            return Err(SctpError::InflightBufferFull.into());
        }
        let ssn = if unordered {
            0
        } else {
            let ch = self
                .channels
                .get_mut(&stream_id)
                .ok_or(SctpError::UnknownStream)?;
            let s = ch.next_ssn;
            ch.next_ssn = s.wrapping_add(1);
            s
        };
        let msg_id = self.next_msg_id;
        self.next_msg_id = self.next_msg_id.wrapping_add(1);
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
                    msg_id,
                    chunk: chunk.clone(),
                    sent_at: now,
                    first_sent_at: now,
                    retransmits: 0,
                    max_retransmits,
                    max_lifetime,
                    gap_acked: false,
                    abandoned: false,
                },
            );
            self.queue_packet(self.remote_tag, vec![SctpChunk::Data(chunk)])?;
        }
        Ok(())
    }

    pub fn handle_timeout(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        match self.state {
            SctpState::CookieWait => {
                let Some(last) = self.last_rto_at else {
                    return Ok(());
                };
                if now < last + rto_for_attempt(self.init_retries) {
                    return Ok(());
                }
                if self.init_retries >= MAX_RETRANSMITS {
                    self.abort_local();
                    return Err(SctpError::MaxRetriesExceeded.into());
                }
                self.init_retries += 1;
                self.last_rto_at = Some(now);
                let init = SctpChunk::Init(SctpInitChunk {
                    initiate_tag: self.local_tag,
                    a_rwnd: DEFAULT_RWND,
                    num_outbound_streams: DEFAULT_MAX_STREAMS,
                    num_inbound_streams: DEFAULT_MAX_STREAMS,
                    initial_tsn: self.next_tsn,
                    params: vec![SctpInitParam::ForwardTsnSupported],
                });
                self.queue_packet(0, vec![init])?;
            }
            SctpState::CookieEchoed => {
                let Some(last) = self.last_rto_at else {
                    return Ok(());
                };
                if now < last + rto_for_attempt(self.init_retries) {
                    return Ok(());
                }
                if self.init_retries >= MAX_RETRANSMITS {
                    self.abort_local();
                    return Err(SctpError::MaxRetriesExceeded.into());
                }
                let Some(cookie) = self.pending_cookie.clone() else {
                    self.abort_local();
                    return Err(SctpError::MissingStateCookie.into());
                };
                self.init_retries += 1;
                self.last_rto_at = Some(now);
                self.queue_packet(self.remote_tag, vec![SctpChunk::CookieEcho(cookie)])?;
            }
            SctpState::Established => {
                let mut tsns: Vec<u32> = self.sent_chunks.keys().copied().collect();
                tsns.sort_by(|&a, &b| tsn_cmp(a, b));
                let mut abandoned_msg_ids: HashSet<u64> = HashSet::new();
                let mut any_timeout = false;

                for &tsn in &tsns {
                    let Some(sent) = self.sent_chunks.get(&tsn) else {
                        continue;
                    };
                    if sent.gap_acked || sent.abandoned {
                        continue;
                    }
                    if now.saturating_duration_since(sent.sent_at)
                        < rto_for_attempt(sent.retransmits)
                    {
                        continue;
                    }
                    let life_expired = sent
                        .max_lifetime
                        .is_some_and(|d| now.saturating_duration_since(sent.first_sent_at) >= d);
                    let retx_expired = sent.max_retransmits.is_some_and(|m| sent.retransmits >= m);
                    if life_expired || retx_expired {
                        abandoned_msg_ids.insert(sent.msg_id);
                    } else if sent.retransmits >= MAX_RETRANSMITS {
                        self.abort_local();
                        return Err(SctpError::MaxRetriesExceeded.into());
                    }
                }

                // Abandon all fragments of any partial-reliable message together.
                if !abandoned_msg_ids.is_empty() {
                    for sent in self.sent_chunks.values_mut() {
                        if abandoned_msg_ids.contains(&sent.msg_id) {
                            sent.abandoned = true;
                        }
                    }
                    self.advance_and_emit_forward_tsn()?;
                }

                let mut retransmit = Vec::new();
                for &tsn in &tsns {
                    let Some(sent) = self.sent_chunks.get_mut(&tsn) else {
                        continue;
                    };
                    if sent.gap_acked || sent.abandoned {
                        continue;
                    }
                    if now.saturating_duration_since(sent.sent_at)
                        < rto_for_attempt(sent.retransmits)
                    {
                        continue;
                    }
                    sent.retransmits += 1;
                    sent.sent_at = now;
                    any_timeout = true;
                    retransmit.push(sent.chunk.clone());
                }
                if any_timeout {
                    self.cwnd = (self.cwnd / 2).max(MAX_CHUNK_USER_DATA);
                }
                for chunk in retransmit {
                    self.queue_packet(self.remote_tag, vec![SctpChunk::Data(chunk)])?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Advance `advanced_peer_ack_point` strictly across a contiguous prefix of
    /// acked or fully-abandoned TSNs (never skipping an unacked reliable TSN).
    fn advance_and_emit_forward_tsn(&mut self) -> WebRtcProtoResult<()> {
        let mut new_adv = self.advanced_peer_ack_point;
        let mut advanced_any = false;
        let mut ordered_streams: HashMap<u16, u16> = HashMap::new();
        let mut to_remove = Vec::new();

        loop {
            let candidate = new_adv.wrapping_add(1);
            let Some(sent) = self.sent_chunks.get(&candidate) else {
                break;
            };
            if !sent.abandoned {
                break;
            }
            if sent.abandoned && !sent.chunk.unordered {
                // RFC 3758 §3.2: omit unordered streams; keep highest abandoned SSN per ordered stream.
                ordered_streams
                    .entry(sent.chunk.stream_id)
                    .and_modify(|ssn| {
                        if ssn_lt(*ssn, sent.chunk.stream_seq) {
                            *ssn = sent.chunk.stream_seq;
                        }
                    })
                    .or_insert(sent.chunk.stream_seq);
            }
            new_adv = candidate;
            to_remove.push(candidate);
            advanced_any = true;
        }

        if !advanced_any {
            return Ok(());
        }
        for tsn in to_remove {
            if let Some(removed) = self.sent_chunks.remove(&tsn) {
                self.inflight_bytes = self
                    .inflight_bytes
                    .saturating_sub(removed.chunk.user_data.len());
            }
        }
        self.advanced_peer_ack_point = new_adv;
        let mut streams: Vec<SctpForwardTsnStream> = ordered_streams
            .into_iter()
            .map(|(stream_id, stream_seq)| SctpForwardTsnStream {
                stream_id,
                stream_seq,
            })
            .collect();
        streams.sort_by_key(|s| s.stream_id);
        self.queue_packet(
            self.remote_tag,
            vec![SctpChunk::ForwardTsn(SctpForwardTsnChunk {
                new_cum_tsn: new_adv,
                streams,
            })],
        )
    }

    pub fn handle_packet(&mut self, now: Instant, raw: &[u8]) -> WebRtcProtoResult<()> {
        if !SctpPacket::verify_checksum(raw) {
            return Err(SctpError::ChecksumMismatch.into());
        }
        let pkt = SctpPacket::decode_exact(Bytes::copy_from_slice(raw)).map_err(SctpError::from)?;
        if pkt.src_port != self.cfg.remote_port || pkt.dst_port != self.cfg.local_port {
            return Err(SctpError::PortMismatch.into());
        }
        let has_init = pkt.chunks.iter().any(|c| matches!(c, SctpChunk::Init(_)));
        if has_init {
            if pkt.verification_tag != 0 || pkt.chunks.len() != 1 {
                return Err(SctpError::InvalidInitPacket.into());
            }
        } else if pkt.verification_tag != self.local_tag {
            return Err(SctpError::InvalidVerificationTag.into());
        }
        for chunk in pkt.chunks {
            self.handle_chunk(now, chunk)?;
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

    fn handle_chunk(&mut self, now: Instant, chunk: SctpChunk) -> WebRtcProtoResult<()> {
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
                    return Err(SctpError::MissingStateCookie.into());
                };
                self.remote_tag = init_ack.initiate_tag;
                self.peer_rwnd = init_ack.a_rwnd;
                self.peer_cum_tsn = Some(init_ack.initial_tsn.wrapping_sub(1));
                self.negotiated_outbound_streams =
                    init_ack.num_inbound_streams.min(DEFAULT_MAX_STREAMS);
                self.negotiated_inbound_streams =
                    init_ack.num_outbound_streams.min(DEFAULT_MAX_STREAMS);
                self.pending_cookie = Some(cookie.clone());
                self.queue_packet(self.remote_tag, vec![SctpChunk::CookieEcho(cookie)])?;
                self.state = SctpState::CookieEchoed;
                self.init_retries = 0;
                self.last_rto_at = Some(now);
            }
            SctpChunk::CookieEcho(cookie) => {
                let Some((peer_tag, peer_tsn, out_s, in_s)) = self.verify_cookie(&cookie.0) else {
                    return Err(SctpError::InvalidStateCookie.into());
                };
                if self.state == SctpState::Established {
                    // RFC 9260 §5.2.4: never wipe active state on a duplicate or mismatched tie-tag COOKIE-ECHO.
                    if peer_tag == self.remote_tag {
                        self.queue_packet(self.remote_tag, vec![SctpChunk::CookieAck])?;
                    }
                    return Ok(());
                }
                self.remote_tag = peer_tag;
                self.peer_cum_tsn = Some(peer_tsn.wrapping_sub(1));
                self.negotiated_outbound_streams = out_s;
                self.negotiated_inbound_streams = in_s;
                self.pending_cookie = None;
                self.init_retries = 0;
                self.queue_packet(self.remote_tag, vec![SctpChunk::CookieAck])?;
                self.state = SctpState::Established;
                self.events
                    .push_back(DataChannelEvent::AssociationEstablished);
                self.flush_pending(now)?;
            }
            SctpChunk::CookieAck => {
                if self.state == SctpState::CookieEchoed {
                    self.pending_cookie = None;
                    self.init_retries = 0;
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
                self.pending_cookie = None;
                self.queue_packet(self.remote_tag, vec![SctpChunk::ShutdownAck])?;
            }
            SctpChunk::ShutdownAck | SctpChunk::Abort(_) => {
                self.abort_local();
            }
            SctpChunk::Sack(sack) => self.on_sack(sack)?,
            SctpChunk::ForwardTsn(fwd) => self.on_forward_tsn(fwd),
            SctpChunk::Data(data) => {
                if self.state != SctpState::Established {
                    return Ok(());
                }
                if data.stream_id >= self.negotiated_inbound_streams {
                    return Err(SctpError::InvalidStreamId.into());
                }
                self.on_data_chunk(now, data)?;
            }
            SctpChunk::Error(_) | SctpChunk::Reconfig(_) | SctpChunk::Unknown { .. } => {}
        }
        Ok(())
    }

    fn on_sack(&mut self, sack: SctpSackChunk) -> WebRtcProtoResult<()> {
        let cum = sack.cum_tsn_ack;
        if tsn_lt(cum, self.cum_tsn_ack_point) {
            return Ok(());
        }
        let cum_advanced = tsn_lt(self.cum_tsn_ack_point, cum);
        if cum_advanced {
            self.cum_tsn_ack_point = cum;
            if tsn_lt(self.advanced_peer_ack_point, cum) {
                self.advanced_peer_ack_point = cum;
            }
            self.cwnd = (self.cwnd.saturating_add(MAX_CHUNK_USER_DATA)).min(MAX_INFLIGHT_BYTES);
        }
        self.peer_rwnd = sack.a_rwnd;

        // Validate and merge sorted non-overlapping gap-ack blocks: O(|gaps| log |gaps|).
        let mut gaps: Vec<(u16, u16)> = sack
            .gap_ack_blocks
            .into_iter()
            .filter_map(|g| {
                (g.start_offset > 0 && g.start_offset <= g.end_offset)
                    .then_some((g.start_offset, g.end_offset))
            })
            .collect();
        gaps.sort_unstable_by_key(|&(s, _)| s);
        let mut merged: Vec<(u16, u16)> = Vec::with_capacity(gaps.len());
        for (s, e) in gaps {
            if let Some(last) = merged.last_mut()
                && s <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }

        // Remove cumulatively acked chunks and update renegeable gap-ack flags in O(|sent| log |gaps|).
        let mut removed_bytes = 0usize;
        self.sent_chunks.retain(|&tsn, sent| {
            if tsn_le(tsn, cum) {
                removed_bytes = removed_bytes.saturating_add(sent.chunk.user_data.len());
                false
            } else {
                let diff = tsn.wrapping_sub(cum);
                sent.gap_acked = u16::try_from(diff).is_ok_and(|off| gap_contains(&merged, off));
                true
            }
        });
        self.inflight_bytes = self.inflight_bytes.saturating_sub(removed_bytes);

        // If previously-abandoned chunks now sit at advanced_peer_ack_point + 1, emit FORWARD-TSN.
        self.advance_and_emit_forward_tsn()
    }

    fn on_forward_tsn(&mut self, fwd: SctpForwardTsnChunk) {
        let cur = self.peer_cum_tsn.unwrap_or(fwd.new_cum_tsn);
        if tsn_lt(cur, fwd.new_cum_tsn) {
            self.peer_cum_tsn = Some(fwd.new_cum_tsn);
            let mut removed_bytes = 0usize;
            self.ooo_chunks.retain(|&tsn, chunk| {
                if tsn_lt(fwd.new_cum_tsn, tsn) {
                    true
                } else {
                    removed_bytes = removed_bytes.saturating_add(chunk.user_data.len());
                    false
                }
            });
            self.ooo_bytes = self.ooo_bytes.saturating_sub(removed_bytes);
            let skipped = &mut self.skipped_tails;
            self.reassembly.retain(|&key, state| {
                if tsn_lt(fwd.new_cum_tsn, state.next_tsn) {
                    true
                } else {
                    skipped.insert(key);
                    false
                }
            });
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
                self.ooo_bytes = self.ooo_bytes.saturating_sub(queued.user_data.len());
                self.peer_cum_tsn = Some(next);
                self.deliver_ordered_chunk(now, queued)?;
            }
        } else if !self.ooo_chunks.contains_key(&data.tsn) {
            if self.ooo_chunks.len() >= MAX_OOO_CHUNKS
                || self.ooo_bytes.saturating_add(data.user_data.len()) > MAX_OOO_BYTES
            {
                return Err(SctpError::OutOfOrderQueueFull.into());
            }
            self.ooo_bytes = self.ooo_bytes.saturating_add(data.user_data.len());
            self.ooo_chunks.insert(data.tsn, data);
        }
        Ok(())
    }

    fn deliver_ordered_chunk(
        &mut self,
        now: Instant,
        data: SctpDataChunk,
    ) -> WebRtcProtoResult<()> {
        let key = (data.stream_id, data.unordered);
        if data.beginning {
            self.skipped_tails.remove(&key);
        }
        let (ppid, payload) = if data.beginning && data.ending {
            if data.user_data.len() as u64 > self.cfg.max_message_size {
                return Err(SctpError::MessageTooLarge.into());
            }
            (data.ppid, data.user_data)
        } else if data.beginning {
            if self.reassembly.len() >= MAX_REASSEMBLY_BUFFERS {
                self.reassembly.retain(|_, p| {
                    now.saturating_duration_since(p.started_at) < STALLED_REASSEMBLY_AGE
                });
                if self.reassembly.len() >= MAX_REASSEMBLY_BUFFERS {
                    return Err(SctpError::ReassemblyLimit.into());
                }
            }
            if data.user_data.len() as u64 > self.cfg.max_message_size {
                return Err(SctpError::MessageTooLarge.into());
            }
            let mut buf = BytesMut::with_capacity(data.user_data.len());
            buf.extend_from_slice(&data.user_data);
            self.reassembly.insert(
                key,
                PartialReassembly {
                    ppid: data.ppid,
                    stream_seq: data.stream_seq,
                    buf,
                    next_tsn: data.tsn.wrapping_add(1),
                    started_at: now,
                },
            );
            return Ok(());
        } else {
            let Some(part) = self.reassembly.get_mut(&key) else {
                // Drop orphaned tail fragments left over after a FORWARD-TSN skip.
                if self.skipped_tails.contains(&key) {
                    if data.ending {
                        self.skipped_tails.remove(&key);
                    }
                    return Ok(());
                }
                return Err(SctpError::UnexpectedContinuation.into());
            };
            if data.tsn != part.next_tsn || (!data.unordered && data.stream_seq != part.stream_seq)
            {
                self.reassembly.remove(&key);
                return Err(SctpError::UnexpectedContinuation.into());
            }
            if part.buf.len().saturating_add(data.user_data.len()) as u64
                > self.cfg.max_message_size
            {
                self.reassembly.remove(&key);
                return Err(SctpError::MessageTooLarge.into());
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
                let msg = DcepMessage::decode_exact(payload).map_err(SctpError::from)?;
                match msg {
                    DcepMessage::Open(open) => {
                        // RFC 8832 §6: DTLS client opens even streams (0, 2, ...); server opens odd (1, 3, ...).
                        let expected_peer_parity = u16::from(self.cfg.is_dtls_client);
                        if data.stream_id % 2 != expected_peer_parity {
                            return Err(SctpError::InvalidStreamParity.into());
                        }
                        if self.channels.get(&data.stream_id).is_some_and(|c| c.open) {
                            return Err(SctpError::StreamAlreadyOpen.into());
                        }
                        if self.channels.len() >= self.cfg.max_channels {
                            return Err(SctpError::ChannelLimitReached.into());
                        }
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
                            .map_err(SctpError::from)?;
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
                let Some(ch) = self.channels.get(&data.stream_id).filter(|c| c.open) else {
                    return Err(SctpError::UnknownStream.into());
                };
                let text = if ppid == PPID_WEBRTC_STRING_EMPTY {
                    String::new()
                } else {
                    String::from_utf8(payload.to_vec()).map_err(|_| SctpError::InvalidUtf8)?
                };
                self.events
                    .push_back(DataChannelEvent::Message(DataChannelMessage {
                        stream_id: data.stream_id,
                        label: ch.label.clone(),
                        protocol: ch.protocol.clone(),
                        payload: DataChannelPayload::Text(text),
                    }));
            }
            PPID_WEBRTC_BINARY | PPID_WEBRTC_BINARY_EMPTY => {
                let Some(ch) = self.channels.get(&data.stream_id).filter(|c| c.open) else {
                    return Err(SctpError::UnknownStream.into());
                };
                let bin = if ppid == PPID_WEBRTC_BINARY_EMPTY {
                    Bytes::new()
                } else {
                    payload
                };
                self.events
                    .push_back(DataChannelEvent::Message(DataChannelMessage {
                        stream_id: data.stream_id,
                        label: ch.label.clone(),
                        protocol: ch.protocol.clone(),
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
        let mut ooo_tsns: Vec<u32> = self.ooo_chunks.keys().copied().collect();
        ooo_tsns.sort_by(|&a, &b| tsn_cmp(a, b));
        let mut gap_ack_blocks = Vec::new();
        let mut range: Option<(u16, u16)> = None;
        for tsn in ooo_tsns {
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
        let a_rwnd = DEFAULT_RWND.saturating_sub(self.ooo_bytes as u32);
        self.queue_packet(
            self.remote_tag,
            vec![SctpChunk::Sack(SctpSackChunk {
                cum_tsn_ack: cum,
                a_rwnd,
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
        let raw = pkt.encode_with_checksum().map_err(SctpError::from)?;
        self.outbound.push_back(raw);
        Ok(())
    }
}

fn gap_contains(merged: &[(u16, u16)], offset: u16) -> bool {
    merged
        .binary_search_by(|&(start, end)| {
            if offset < start {
                Ordering::Greater
            } else if offset > end {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}

#[inline]
fn tsn_cmp(a: u32, b: u32) -> Ordering {
    (a.wrapping_sub(b) as i32).cmp(&0)
}

#[inline]
fn tsn_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
fn tsn_le(a: u32, b: u32) -> bool {
    a == b || tsn_lt(a, b)
}

#[inline]
fn ssn_lt(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) < 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::WebRtcProtoError;

    fn pump(a: &mut SctpDataChannelEngine, b: &mut SctpDataChannelEngine, now: Instant) -> bool {
        let mut moved = false;
        while let Some(pkt) = a.pop_outgoing() {
            b.handle_packet(now, &pkt).unwrap();
            moved = true;
        }
        moved
    }

    fn establish_pair(t0: Instant) -> (SctpDataChannelEngine, SctpDataChannelEngine) {
        let mut client = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, true));
        let mut server = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, false));
        client.connect(t0).unwrap();
        for _ in 0..8 {
            if !pump(&mut client, &mut server, t0) && !pump(&mut server, &mut client, t0) {
                break;
            }
        }
        assert!(client.is_established() && server.is_established());
        (client, server)
    }

    #[test]
    fn sctp_dcep_handshake_fragmentation_sack_and_forward_tsn() {
        let t0 = Instant::now();
        let (mut client, mut server) = establish_pair(t0);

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
        let _dropped_f0 = client.pop_outgoing().unwrap();
        while let Some(pkt) = client.pop_outgoing() {
            server.handle_packet(t0, &pkt).unwrap();
        }
        pump(&mut server, &mut client, t0);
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

    #[test]
    fn cookie_echoed_backs_off_and_aborts_without_busy_loop() {
        let t0 = Instant::now();
        let mut client = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, true));
        let mut server = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, false));
        client.connect(t0).unwrap();
        let init = client.pop_outgoing().unwrap();
        server.handle_packet(t0, &init).unwrap();
        let init_ack = server.pop_outgoing().unwrap();
        client.handle_packet(t0, &init_ack).unwrap();
        assert_eq!(client.state(), SctpState::CookieEchoed);
        let _dropped_cookie = client.pop_outgoing().unwrap();

        let mut now = t0;
        let mut expected_delay = DEFAULT_RTO;
        for attempt in 0..MAX_RETRANSMITS {
            let next = client.next_timeout().unwrap();
            assert_eq!(next, now + expected_delay, "attempt {attempt}");
            now = next;
            client.handle_timeout(now).unwrap();
            let retx = client.pop_outgoing().unwrap();
            let pkt = SctpPacket::decode_exact(retx).unwrap();
            assert!(matches!(pkt.chunks.as_slice(), [SctpChunk::CookieEcho(_)]));
            assert!(client.next_timeout().unwrap() > now);
            expected_delay = rto_for_attempt(attempt + 1);
        }
        now = client.next_timeout().unwrap();
        assert!(matches!(
            client.handle_timeout(now),
            Err(WebRtcProtoError::Sctp(SctpError::MaxRetriesExceeded))
        ));
        assert_eq!(client.state(), SctpState::Closed);
    }

    #[test]
    fn port_and_vtag_validation_and_cookie_echo_preserves_established_state() {
        let t0 = Instant::now();
        let (mut client, mut server) = establish_pair(t0);
        let sid = client
            .open_channel(t0, "keep", "", DcepChannelType::Reliable, 0)
            .unwrap();
        for _ in 0..4 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }

        // Wrong port rejected.
        let bad_port = SctpPacket {
            src_port: 9999,
            dst_port: 5000,
            verification_tag: server.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::Heartbeat(Bytes::from_static(b"hb"))],
        }
        .encode_with_checksum()
        .unwrap();
        assert!(matches!(
            server.handle_packet(t0, &bad_port),
            Err(WebRtcProtoError::Sctp(SctpError::PortMismatch))
        ));

        // Wrong vtag rejected.
        let bad_vtag = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: server.local_tag.wrapping_add(1),
            checksum: 0,
            chunks: vec![SctpChunk::Heartbeat(Bytes::from_static(b"hb"))],
        }
        .encode_with_checksum()
        .unwrap();
        assert!(matches!(
            server.handle_packet(t0, &bad_vtag),
            Err(WebRtcProtoError::Sctp(SctpError::InvalidVerificationTag))
        ));

        // INIT with non-zero vtag rejected.
        let bad_init = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: 123,
            checksum: 0,
            chunks: vec![SctpChunk::Init(SctpInitChunk {
                initiate_tag: 99,
                a_rwnd: DEFAULT_RWND,
                num_outbound_streams: 4,
                num_inbound_streams: 4,
                initial_tsn: 1,
                params: vec![],
            })],
        }
        .encode_with_checksum()
        .unwrap();
        assert!(matches!(
            server.handle_packet(t0, &bad_init),
            Err(WebRtcProtoError::Sctp(SctpError::InvalidInitPacket))
        ));

        // Duplicate COOKIE-ECHO with mismatched tie-tag must NOT wipe established channel state.
        let forged_peer_cookie = server.sign_cookie(server.remote_tag.wrapping_add(7), 999, 8, 8);
        let dup = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: server.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::CookieEcho(RedactedCookie(forged_peer_cookie))],
        }
        .encode_with_checksum()
        .unwrap();
        server.handle_packet(t0, &dup).unwrap();
        assert_eq!(server.channel_by_label("keep"), Some(sid));
        assert!(server.is_established());
    }

    #[test]
    fn sack_gap_blocks_are_bounded_renegeable_and_wraparound_safe() {
        let t0 = Instant::now();
        let (mut client, mut server) = establish_pair(t0);
        // Set TSN right across u32::MAX -> 0 boundary.
        client.next_tsn = u32::MAX;
        client.cum_tsn_ack_point = u32::MAX - 1;
        client.advanced_peer_ack_point = u32::MAX - 1;
        server.peer_cum_tsn = Some(u32::MAX - 1);

        let sid = client
            .open_channel(t0, "wrap", "", DcepChannelType::Reliable, 0)
            .unwrap();
        client.send_text(t0, sid, "msg1").unwrap();
        client.send_text(t0, sid, "msg2").unwrap();
        let _ = client.pop_outgoing(); // DCEP OPEN (TSN = u32::MAX)
        let _ = client.pop_outgoing(); // msg1 (TSN = 0)
        let _ = client.pop_outgoing(); // msg2 (TSN = 1)

        // Malicious SACK with 64 huge (0..65535) gap blocks must finish instantly without CPU blowup,
        // and gap-acked TSN=1 must remain renegeable until cum_tsn_ack covers it.
        let sack = SctpSackChunk {
            cum_tsn_ack: u32::MAX - 1,
            a_rwnd: DEFAULT_RWND,
            gap_ack_blocks: vec![
                SctpGapAckBlock {
                    start_offset: 1,
                    end_offset: u16::MAX,
                };
                64
            ],
            dup_tsns: Vec::new(),
        };
        client.on_sack(sack).unwrap();
        assert_eq!(client.sent_chunks.len(), 3);
        assert!(client.sent_chunks.values().all(|s| s.gap_acked));

        // Renege gap ack via SACK with empty gap list -> chunks become eligible for retransmit again.
        client
            .on_sack(SctpSackChunk {
                cum_tsn_ack: u32::MAX - 1,
                a_rwnd: DEFAULT_RWND,
                gap_ack_blocks: vec![],
                dup_tsns: Vec::new(),
            })
            .unwrap();
        assert!(client.sent_chunks.values().all(|s| !s.gap_acked));
    }

    #[test]
    fn forward_tsn_never_skips_unacked_reliable_tsn_and_omits_unordered() {
        let t0 = Instant::now();
        let (mut client, mut server) = establish_pair(t0);
        let rel = client
            .open_channel(t0, "rel", "", DcepChannelType::Reliable, 0)
            .unwrap();
        let pr = client
            .open_channel(t0, "pr", "", DcepChannelType::PartialReliableRexmit, 0)
            .unwrap();
        let pr_unord = client
            .open_channel(
                t0,
                "pru",
                "",
                DcepChannelType::PartialReliableRexmitUnordered,
                0,
            )
            .unwrap();
        for _ in 0..8 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }

        // Send reliable first, then partial-reliable.
        client.send_text(t0, rel, "must-arrive").unwrap();
        client.send_text(t0, pr, "can-drop").unwrap();
        client
            .send_text(t0, pr_unord, "can-drop-unordered")
            .unwrap();
        client.outbound.clear(); // simulate packet loss

        let t1 = t0 + DEFAULT_RTO + Duration::from_millis(10);
        client.handle_timeout(t1).unwrap();
        // MUST NOT emit FORWARD-TSN skipping `must-arrive`!
        while let Some(pkt) = client.pop_outgoing() {
            let parsed = SctpPacket::decode_exact(pkt).unwrap();
            assert!(
                !parsed
                    .chunks
                    .iter()
                    .any(|c| matches!(c, SctpChunk::ForwardTsn(_)))
            );
        }

        // Once reliable chunk is acked, FORWARD-TSN advances over both partial-reliable chunks
        // and omits the unordered stream from `streams` per RFC 3758 §3.2.
        let rel_tsn = client
            .sent_chunks
            .iter()
            .find(|(_, s)| s.chunk.stream_id == rel)
            .map(|(&tsn, _)| tsn)
            .unwrap();
        client
            .on_sack(SctpSackChunk {
                cum_tsn_ack: rel_tsn,
                a_rwnd: DEFAULT_RWND,
                gap_ack_blocks: vec![],
                dup_tsns: vec![],
            })
            .unwrap();
        let fwd_pkt = client.pop_outgoing().unwrap();
        let parsed = SctpPacket::decode_exact(fwd_pkt).unwrap();
        let [SctpChunk::ForwardTsn(fwd)] = parsed.chunks.as_slice() else {
            panic!("expected ForwardTsn");
        };
        assert_eq!(fwd.streams.len(), 1);
        assert_eq!(fwd.streams[0].stream_id, pr);
    }

    #[test]
    fn dcep_parity_unopened_stream_ooo_byte_cap_and_orphan_tail() {
        let t0 = Instant::now();
        let (_client, mut server) = establish_pair(t0);

        // Peer (client) sending DCEP OPEN on odd stream 1 violates RFC 8832 §6 parity.
        let bad_open = SctpDataChunk {
            unordered: false,
            beginning: true,
            ending: true,
            tsn: server.peer_cum_tsn.unwrap().wrapping_add(1),
            stream_id: 1,
            stream_seq: 0,
            ppid: PPID_DCEP,
            user_data: DcepMessage::Open(DataChannelOpen {
                channel_type: DcepChannelType::Reliable,
                priority: 256,
                reliability_parameter: 0,
                label: "bad".into(),
                protocol: String::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        };
        let pkt = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: server.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::Data(bad_open)],
        }
        .encode_with_checksum()
        .unwrap();
        assert!(matches!(
            server.handle_packet(t0, &pkt),
            Err(WebRtcProtoError::Sctp(SctpError::InvalidStreamParity))
        ));

        // Data on unopened stream 0 rejected.
        let unopened = SctpDataChunk {
            unordered: false,
            beginning: true,
            ending: true,
            tsn: server.peer_cum_tsn.unwrap().wrapping_add(1),
            stream_id: 0,
            stream_seq: 0,
            ppid: PPID_WEBRTC_STRING,
            user_data: Bytes::from_static(b"hi"),
        };
        let pkt2 = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: server.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::Data(unopened)],
        }
        .encode_with_checksum()
        .unwrap();
        assert!(matches!(
            server.handle_packet(t0, &pkt2),
            Err(WebRtcProtoError::Sctp(SctpError::UnknownStream))
        ));

        // Orphaned continuation tail after FORWARD-TSN is silently dropped (not an error).
        let base_tsn = server.peer_cum_tsn.unwrap();
        server.reassembly.insert(
            (0, false),
            PartialReassembly {
                ppid: PPID_WEBRTC_STRING,
                stream_seq: 0,
                buf: BytesMut::from(&b"part"[..]),
                next_tsn: base_tsn.wrapping_add(1),
                started_at: t0,
            },
        );
        server.on_forward_tsn(SctpForwardTsnChunk {
            new_cum_tsn: base_tsn.wrapping_add(2),
            streams: vec![SctpForwardTsnStream {
                stream_id: 0,
                stream_seq: 0,
            }],
        });
        let orphan_tail = SctpDataChunk {
            unordered: false,
            beginning: false,
            ending: true,
            tsn: base_tsn.wrapping_add(3),
            stream_id: 0,
            stream_seq: 0,
            ppid: PPID_WEBRTC_STRING,
            user_data: Bytes::from_static(b"tail"),
        };
        let pkt3 = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: server.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::Data(orphan_tail)],
        }
        .encode_with_checksum()
        .unwrap();
        assert!(server.handle_packet(t0, &pkt3).is_ok());

        // Out-of-order byte cap enforced.
        let mut ooo_server = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, false));
        ooo_server.state = SctpState::Established;
        ooo_server.peer_cum_tsn = Some(10);
        ooo_server.ooo_bytes = MAX_OOO_BYTES - 10;
        let big_ooo = SctpDataChunk {
            unordered: false,
            beginning: true,
            ending: true,
            tsn: 15,
            stream_id: 0,
            stream_seq: 0,
            ppid: PPID_WEBRTC_BINARY,
            user_data: Bytes::from(vec![0u8; 20]),
        };
        assert!(matches!(
            ooo_server.on_data_chunk(t0, big_ooo),
            Err(WebRtcProtoError::Sctp(SctpError::OutOfOrderQueueFull))
        ));
    }
}
