//! Pure Sans-I/O SCTP-over-DTLS + DCEP DataChannel state machine (RFC 8831 / RFC 8832 / RFC 3758).

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use hmac::{Hmac, Mac};
use rand::Rng;
use sha2::Sha256;
use thiserror::Error;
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

use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

type HmacSha256 = Hmac<Sha256>;

pub const DEFAULT_SCTP_PORT: u16 = 5000;
pub const DEFAULT_MAX_MESSAGE_SIZE: u64 = 65_536;
pub const HARD_MAX_MESSAGE_SIZE: u64 = 256 * 1024;
const MAX_CHUNK_USER_DATA: usize = 1024;
const MAX_INFLIGHT_BYTES: usize = 256 * 1024;
const MAX_SEND_QUEUE_BYTES: usize = 256 * 1024;
const MAX_OOO_CHUNKS: usize = 256;
const MAX_OOO_BYTES: usize = 256 * 1024;
const MAX_OOO_WINDOW: u32 = u16::MAX as u32;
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
    #[error("SCTP DATA chunk has no user data")]
    NoUserData,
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
    #[error("SACK cumulative TSN ack exceeds highest sent TSN")]
    InvalidAckTsn,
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

/// Per-message or per-stream DATA rejections must still advance `peer_cum_tsn` and emit SACK
/// so a malformed message on one DataChannel cannot wedge the entire SCTP association.
/// Backpressure errors such as `InflightBufferFull` are excluded so the peer retransmits later.
fn is_recoverable_data_rejection(err: &WebRtcProtoError) -> bool {
    matches!(
        err,
        WebRtcProtoError::Sctp(
            SctpError::MessageTooLarge
                | SctpError::ReassemblyLimit
                | SctpError::UnexpectedContinuation
                | SctpError::Dcep(_)
                | SctpError::InvalidStreamParity
                | SctpError::StreamAlreadyOpen
                | SctpError::ChannelLimitReached
                | SctpError::UnknownStream
                | SctpError::InvalidUtf8
                | SctpError::InvalidStreamId
        )
    )
}

#[inline]
fn rto_for_attempt(attempt: u32) -> Duration {
    DEFAULT_RTO
        .saturating_mul(1u32 << attempt.min(5))
        .min(MAX_RTO)
}

// Keep the SCTP layer in the error chain when a wire operation propagates
// directly from a WebRTC engine method.
impl From<SctpFormatError> for WebRtcProtoError {
    fn from(error: SctpFormatError) -> Self {
        Self::Sctp(SctpError::Format(error))
    }
}

impl From<DcepError> for WebRtcProtoError {
    fn from(error: DcepError) -> Self {
        Self::Sctp(SctpError::Dcep(error))
    }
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
struct UnsentDataChunk {
    msg_id: u64,
    unordered: bool,
    beginning: bool,
    ending: bool,
    stream_id: u16,
    stream_seq: u16,
    ppid: u32,
    user_data: Bytes,
    max_retransmits: Option<u32>,
    max_lifetime: Option<Duration>,
}

#[derive(Debug, Clone)]
struct PendingForwardTsn {
    new_cum_tsn: u32,
    streams: Vec<SctpForwardTsnStream>,
    sent_at: Instant,
    retransmits: u32,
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
    unsent_chunks: VecDeque<UnsentDataChunk>,
    unsent_bytes: usize,
    sent_chunks: HashMap<u32, SentDataChunk>,
    inflight_bytes: usize,
    pending_forward_tsn: Option<PendingForwardTsn>,
    ooo_chunks: HashMap<u32, SctpDataChunk>,
    ooo_bytes: usize,
    reassembly: HashMap<(u16, bool), PartialReassembly>,
    skipped_tails: HashSet<(u16, bool)>,
    skipped_ordered_ssn: HashMap<u16, u16>,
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
            unsent_chunks: VecDeque::new(),
            unsent_bytes: 0,
            sent_chunks: HashMap::new(),
            inflight_bytes: 0,
            pending_forward_tsn: None,
            ooo_chunks: HashMap::new(),
            ooo_bytes: 0,
            reassembly: HashMap::new(),
            skipped_tails: HashSet::new(),
            skipped_ordered_ssn: HashMap::new(),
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
            SctpState::Established => {
                let data_deadline = self
                    .sent_chunks
                    .values()
                    .filter(|s| !s.gap_acked && !s.abandoned)
                    .map(|s| s.sent_at + rto_for_attempt(s.retransmits))
                    .min();
                let fwd_deadline = self
                    .pending_forward_tsn
                    .as_ref()
                    .map(|f| f.sent_at + rto_for_attempt(f.retransmits));
                match (data_deadline, fwd_deadline) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            }
            _ => None,
        }
    }

    fn effective_window(&self) -> usize {
        self.cwnd
            .min(self.peer_rwnd as usize)
            .min(MAX_INFLIGHT_BYTES)
    }

    fn send_queue_available(&self) -> usize {
        MAX_SEND_QUEUE_BYTES.saturating_sub(self.inflight_bytes.saturating_add(self.unsent_bytes))
    }

    fn abort_local(&mut self) {
        self.state = SctpState::Closed;
        self.pending_sack = false;
        self.channels.clear();
        self.pending_cookie = None;
        self.last_rto_at = None;
        self.init_retries = 0;
        self.unsent_chunks.clear();
        self.unsent_bytes = 0;
        self.sent_chunks.clear();
        self.inflight_bytes = 0;
        self.pending_forward_tsn = None;
        self.ooo_chunks.clear();
        self.ooo_bytes = 0;
        self.reassembly.clear();
        self.skipped_tails.clear();
        self.skipped_ordered_ssn.clear();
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
        let open_msg = DcepMessage::Open(DataChannelOpen {
            channel_type,
            priority: 256,
            reliability_parameter,
            label: label.to_owned(),
            protocol: protocol.to_owned(),
        });
        let bytes = open_msg.encode_to_bytes()?;
        if bytes.len() > self.send_queue_available() {
            return Err(SctpError::InflightBufferFull.into());
        }
        let new_frags = build_fragments(
            self.next_msg_id,
            sid,
            PPID_DCEP,
            bytes,
            false,
            0,
            None,
            None,
        );
        let encoded = self.prepare_immediate_packets(&new_frags)?;
        self.next_local_stream_id = sid.saturating_add(2);
        self.channels.insert(
            sid,
            ChannelState {
                label: label.to_owned(),
                protocol: protocol.to_owned(),
                channel_type,
                reliability_param: reliability_parameter,
                next_ssn: 1,
                open: true,
            },
        );
        self.next_msg_id = self.next_msg_id.wrapping_add(1);
        self.commit_enqueue_and_drain(now, new_frags, encoded);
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
            self.send_on_channel_or_open(now, label, protocol, &payload)?;
            return Ok(true);
        }
        if self.state == SctpState::ShutdownPending {
            return Ok(false);
        }
        let payload_len = match &payload {
            DataChannelPayload::Text(s) => s.len(),
            DataChannelPayload::Binary(b) => b.len(),
        };
        let entry_bytes = pending_entry_bytes(label, protocol, &payload);
        if payload_len as u64 > self.cfg.max_message_size
            || self.pending_messages.len() >= MAX_PENDING_MESSAGES
            || self.pending_bytes.saturating_add(entry_bytes) > MAX_PENDING_MESSAGE_BYTES
        {
            return Ok(false);
        }
        self.pending_bytes = self.pending_bytes.saturating_add(entry_bytes);
        self.pending_messages
            .push_back((label.to_owned(), protocol.to_owned(), payload));
        Ok(true)
    }

    fn send_on_channel_or_open(
        &mut self,
        now: Instant,
        label: &str,
        protocol: &str,
        payload: &DataChannelPayload,
    ) -> WebRtcProtoResult<()> {
        let (ppid, data) = payload_ppid_and_bytes(payload);
        if data.len() as u64 > self.cfg.max_message_size {
            return Err(SctpError::MessageTooLarge.into());
        }
        if let Some(sid) = self.channel_by_label(label) {
            if data.len() > self.send_queue_available() {
                return Err(SctpError::InflightBufferFull.into());
            }
            let ch = self
                .channels
                .get(&sid)
                .filter(|c| c.open)
                .ok_or(SctpError::UnknownStream)?;
            let unordered = ch.channel_type.is_unordered();
            let (max_retx, max_life) = reliability_for_channel(ch);
            let ssn = if unordered { 0 } else { ch.next_ssn };
            let new_frags = build_fragments(
                self.next_msg_id,
                sid,
                ppid,
                data,
                unordered,
                ssn,
                max_retx,
                max_life,
            );
            let encoded = self.prepare_immediate_packets(&new_frags)?;
            if !unordered {
                let ch = self.channels.get_mut(&sid).expect("checked open channel");
                ch.next_ssn = ssn.wrapping_add(1);
            }
            self.next_msg_id = self.next_msg_id.wrapping_add(1);
            self.commit_enqueue_and_drain(now, new_frags, encoded);
            return Ok(());
        }

        if self.channels.len() >= self.cfg.max_channels {
            return Err(SctpError::ChannelLimitReached.into());
        }
        let sid = self.next_local_stream_id;
        if sid >= self.negotiated_outbound_streams {
            return Err(SctpError::StreamsExhausted.into());
        }
        let open_bytes = DcepMessage::Open(DataChannelOpen {
            channel_type: DcepChannelType::Reliable,
            priority: 256,
            reliability_parameter: 0,
            label: label.to_owned(),
            protocol: protocol.to_owned(),
        })
        .encode_to_bytes()?;
        let needed = open_bytes.len().saturating_add(data.len());
        if needed > MAX_SEND_QUEUE_BYTES {
            return Err(SctpError::MessageTooLarge.into());
        }
        if needed > self.send_queue_available() {
            return Err(SctpError::InflightBufferFull.into());
        }
        let mut new_frags = build_fragments(
            self.next_msg_id,
            sid,
            PPID_DCEP,
            open_bytes,
            false,
            0,
            None,
            None,
        );
        new_frags.extend(build_fragments(
            self.next_msg_id.wrapping_add(1),
            sid,
            ppid,
            data,
            false,
            1,
            None,
            None,
        ));
        let encoded = self.prepare_immediate_packets(&new_frags)?;
        self.next_local_stream_id = sid.saturating_add(2);
        self.channels.insert(
            sid,
            ChannelState {
                label: label.to_owned(),
                protocol: protocol.to_owned(),
                channel_type: DcepChannelType::Reliable,
                reliability_param: 0,
                next_ssn: 2,
                open: true,
            },
        );
        self.next_msg_id = self.next_msg_id.wrapping_add(2);
        self.commit_enqueue_and_drain(now, new_frags, encoded);
        self.events.push_back(DataChannelEvent::ChannelOpened {
            stream_id: sid,
            label: label.to_owned(),
            protocol: protocol.to_owned(),
        });
        Ok(())
    }

    fn flush_pending(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        let mut first_err: Option<WebRtcProtoError> = None;
        while let Some((label, protocol, payload)) = self.pending_messages.front() {
            let wire_len = payload_wire_len(payload);
            let existing = self.channel_by_label(label);
            let permanent_err: Option<WebRtcProtoError> =
                if wire_len as u64 > self.cfg.max_message_size {
                    Some(SctpError::MessageTooLarge.into())
                } else if existing.is_none() {
                    if self.channels.len() >= self.cfg.max_channels {
                        Some(SctpError::ChannelLimitReached.into())
                    } else if self.next_local_stream_id >= self.negotiated_outbound_streams {
                        Some(SctpError::StreamsExhausted.into())
                    } else {
                        match DcepMessage::Open(DataChannelOpen {
                            channel_type: DcepChannelType::Reliable,
                            priority: 256,
                            reliability_parameter: 0,
                            label: label.clone(),
                            protocol: protocol.clone(),
                        })
                        .encode_to_bytes()
                        {
                            Ok(open_bytes) => {
                                let needed = open_bytes.len().saturating_add(wire_len);
                                if needed > MAX_SEND_QUEUE_BYTES {
                                    Some(SctpError::MessageTooLarge.into())
                                } else if needed > self.send_queue_available() {
                                    break;
                                } else {
                                    None
                                }
                            }
                            Err(err) => Some(SctpError::from(err).into()),
                        }
                    }
                } else if wire_len > MAX_SEND_QUEUE_BYTES {
                    Some(SctpError::MessageTooLarge.into())
                } else if wire_len > self.send_queue_available() {
                    break;
                } else {
                    None
                };

            let (label, protocol, payload) = self.pending_messages.pop_front().expect("checked");
            if let Some(err) = permanent_err {
                let entry_bytes = pending_entry_bytes(&label, &protocol, &payload);
                self.pending_bytes = self.pending_bytes.saturating_sub(entry_bytes);
                if first_err.is_none() {
                    first_err = Some(err);
                }
                continue;
            }
            if let Err(err) = self.send_on_channel_or_open(now, &label, &protocol, &payload) {
                self.pending_messages.push_front((label, protocol, payload));
                return Err(err);
            }
            let entry_bytes = pending_entry_bytes(&label, &protocol, &payload);
            self.pending_bytes = self.pending_bytes.saturating_sub(entry_bytes);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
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
        let (max_retx, max_life) = reliability_for_channel(ch);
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
        if data.len() > self.send_queue_available() {
            return Err(SctpError::InflightBufferFull.into());
        }
        let ssn = if unordered {
            0
        } else {
            self.channels
                .get(&stream_id)
                .ok_or(SctpError::UnknownStream)?
                .next_ssn
        };
        let new_frags = build_fragments(
            self.next_msg_id,
            stream_id,
            ppid,
            data,
            unordered,
            ssn,
            max_retransmits,
            max_lifetime,
        );
        let encoded = self.prepare_immediate_packets(&new_frags)?;
        if !unordered {
            let ch = self.channels.get_mut(&stream_id).expect("checked stream");
            ch.next_ssn = ssn.wrapping_add(1);
        }
        self.next_msg_id = self.next_msg_id.wrapping_add(1);
        self.commit_enqueue_and_drain(now, new_frags, encoded);
        Ok(())
    }

    fn prepare_immediate_packets(
        &self,
        new_frags: &[UnsentDataChunk],
    ) -> WebRtcProtoResult<Vec<(u32, SctpDataChunk, Bytes)>> {
        if self.state != SctpState::Established {
            return Ok(Vec::new());
        }
        let mut encoded = Vec::new();
        let mut inflight = self.inflight_bytes;
        let mut tsn = self.next_tsn;
        let window = self.effective_window();
        for front in self.unsent_chunks.iter().chain(new_frags.iter()) {
            let chunk_len = front.user_data.len();
            if inflight > 0 && inflight.saturating_add(chunk_len) > window {
                break;
            }
            let chunk = SctpDataChunk {
                unordered: front.unordered,
                beginning: front.beginning,
                ending: front.ending,
                tsn,
                stream_id: front.stream_id,
                stream_seq: front.stream_seq,
                ppid: front.ppid,
                user_data: front.user_data.clone(),
            };
            let raw = self.encode_packet(self.remote_tag, vec![SctpChunk::Data(chunk.clone())])?;
            encoded.push((tsn, chunk, raw));
            tsn = tsn.wrapping_add(1);
            inflight = inflight.saturating_add(chunk_len);
        }
        Ok(encoded)
    }

    fn commit_enqueue_and_drain(
        &mut self,
        now: Instant,
        new_frags: Vec<UnsentDataChunk>,
        encoded: Vec<(u32, SctpDataChunk, Bytes)>,
    ) {
        for frag in new_frags {
            self.unsent_bytes = self.unsent_bytes.saturating_add(frag.user_data.len());
            self.unsent_chunks.push_back(frag);
        }
        for (tsn, chunk, raw) in encoded {
            let unsent = self.unsent_chunks.pop_front().expect("prepared front");
            let chunk_len = unsent.user_data.len();
            self.unsent_bytes = self.unsent_bytes.saturating_sub(chunk_len);
            self.next_tsn = tsn.wrapping_add(1);
            self.inflight_bytes = self.inflight_bytes.saturating_add(chunk_len);
            self.sent_chunks.insert(
                tsn,
                SentDataChunk {
                    msg_id: unsent.msg_id,
                    chunk,
                    sent_at: now,
                    first_sent_at: now,
                    retransmits: 0,
                    max_retransmits: unsent.max_retransmits,
                    max_lifetime: unsent.max_lifetime,
                    gap_acked: false,
                    abandoned: false,
                },
            );
            self.outbound.push_back(raw);
        }
    }

    fn drain_unsent(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        let encoded = self.prepare_immediate_packets(&[])?;
        self.commit_enqueue_and_drain(now, Vec::new(), encoded);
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
                let init = SctpChunk::Init(SctpInitChunk {
                    initiate_tag: self.local_tag,
                    a_rwnd: DEFAULT_RWND,
                    num_outbound_streams: DEFAULT_MAX_STREAMS,
                    num_inbound_streams: DEFAULT_MAX_STREAMS,
                    initial_tsn: self.next_tsn,
                    params: vec![SctpInitParam::ForwardTsnSupported],
                });
                let raw = self.encode_packet(0, vec![init])?;
                self.init_retries += 1;
                self.last_rto_at = Some(now);
                self.outbound.push_back(raw);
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
                let raw =
                    self.encode_packet(self.remote_tag, vec![SctpChunk::CookieEcho(cookie)])?;
                self.init_retries += 1;
                self.last_rto_at = Some(now);
                self.outbound.push_back(raw);
            }
            SctpState::Established => {
                let mut tsns: Vec<u32> = self.sent_chunks.keys().copied().collect();
                tsns.sort_by(|&a, &b| tsn_cmp(a, b));
                let mut abandoned_msg_ids: HashSet<u64> = HashSet::new();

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
                    let mut newly_abandoned = Vec::new();
                    for (&tsn, sent) in self.sent_chunks.iter_mut() {
                        if !sent.abandoned && abandoned_msg_ids.contains(&sent.msg_id) {
                            sent.abandoned = true;
                            newly_abandoned.push(tsn);
                        }
                    }
                    if let Err(err) = self.advance_and_emit_forward_tsn(now) {
                        for tsn in newly_abandoned {
                            if let Some(sent) = self.sent_chunks.get_mut(&tsn) {
                                sent.abandoned = false;
                            }
                        }
                        return Err(err);
                    }
                }

                // Retransmit pending FORWARD-TSN on T3-rtx expiry per RFC 3758 §3.5.
                let retx_fwd_pkt = if let Some(fwd) = self.pending_forward_tsn.as_ref()
                    && now.saturating_duration_since(fwd.sent_at)
                        >= rto_for_attempt(fwd.retransmits)
                {
                    if fwd.retransmits >= MAX_RETRANSMITS {
                        self.abort_local();
                        return Err(SctpError::MaxRetriesExceeded.into());
                    }
                    let chunk = SctpForwardTsnChunk {
                        new_cum_tsn: fwd.new_cum_tsn,
                        streams: fwd.streams.clone(),
                    };
                    Some(self.encode_packet(self.remote_tag, vec![SctpChunk::ForwardTsn(chunk)])?)
                } else {
                    None
                };

                let mut retx_tsns = Vec::new();
                let mut retx_data_pkts = Vec::new();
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
                    let raw = self.encode_packet(
                        self.remote_tag,
                        vec![SctpChunk::Data(sent.chunk.clone())],
                    )?;
                    retx_tsns.push(tsn);
                    retx_data_pkts.push(raw);
                }

                let any_timeout = retx_fwd_pkt.is_some() || !retx_tsns.is_empty();
                if let Some(raw) = retx_fwd_pkt {
                    let fwd = self
                        .pending_forward_tsn
                        .as_mut()
                        .expect("encoded pending forward-tsn");
                    fwd.retransmits += 1;
                    fwd.sent_at = now;
                    self.outbound.push_back(raw);
                }
                for (tsn, raw) in retx_tsns.into_iter().zip(retx_data_pkts) {
                    let sent = self.sent_chunks.get_mut(&tsn).expect("encoded sent chunk");
                    sent.retransmits += 1;
                    sent.sent_at = now;
                    self.outbound.push_back(raw);
                }
                if any_timeout {
                    self.cwnd = (self.cwnd / 2).max(MAX_CHUNK_USER_DATA);
                }
                let progress = self.resume_after_send_progress(now);
                self.flush_sack()?;
                progress?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Advance `advanced_peer_ack_point` strictly across a contiguous prefix of
    /// acked or fully-abandoned TSNs (never skipping an unacked reliable TSN).
    fn advance_and_emit_forward_tsn(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        let mut new_adv = self.advanced_peer_ack_point;
        let mut advanced_any = false;
        let mut ordered_streams: HashMap<u16, u16> = self
            .pending_forward_tsn
            .as_ref()
            .map(|p| {
                p.streams
                    .iter()
                    .map(|s| (s.stream_id, s.stream_seq))
                    .collect()
            })
            .unwrap_or_default();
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
        let mut streams: Vec<SctpForwardTsnStream> = ordered_streams
            .into_iter()
            .map(|(stream_id, stream_seq)| SctpForwardTsnStream {
                stream_id,
                stream_seq,
            })
            .collect();
        streams.sort_by_key(|s| s.stream_id);
        let chunk = SctpForwardTsnChunk {
            new_cum_tsn: new_adv,
            streams: streams.clone(),
        };
        let raw = SctpPacket {
            src_port: self.cfg.local_port,
            dst_port: self.cfg.remote_port,
            verification_tag: self.remote_tag,
            checksum: 0,
            chunks: vec![SctpChunk::ForwardTsn(chunk)],
        }
        .encode_with_checksum()?;
        for tsn in to_remove {
            if let Some(removed) = self.sent_chunks.remove(&tsn) {
                self.inflight_bytes = self
                    .inflight_bytes
                    .saturating_sub(removed.chunk.user_data.len());
            }
        }
        self.advanced_peer_ack_point = new_adv;
        self.pending_forward_tsn = Some(PendingForwardTsn {
            new_cum_tsn: new_adv,
            streams,
            sent_at: now,
            retransmits: 0,
        });
        self.outbound.push_back(raw);
        Ok(())
    }

    pub fn handle_packet(&mut self, now: Instant, raw: &[u8]) -> WebRtcProtoResult<()> {
        if !SctpPacket::verify_checksum(raw) {
            return Err(SctpError::ChecksumMismatch.into());
        }
        let pkt = SctpPacket::decode_exact(Bytes::copy_from_slice(raw))?;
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
        let mut first_err = None;
        for chunk in pkt.chunks {
            if let Err(err) = self.handle_chunk(now, chunk) {
                if !is_recoverable_data_rejection(&err) {
                    // A committed prefix still needs its SACK if a later chunk stalls.
                    self.flush_sack()?;
                    return Err(err);
                }
                first_err.get_or_insert(err);
            }
        }
        self.flush_sack()?;
        first_err.map_or(Ok(()), Err)
    }

    fn flush_sack(&mut self) -> WebRtcProtoResult<()> {
        if self.pending_sack && self.state == SctpState::Established {
            self.emit_sack()?;
            self.pending_sack = false;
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
                if self.state != SctpState::Established {
                    return Err(SctpError::NotEstablished.into());
                }
                self.queue_packet(self.remote_tag, vec![SctpChunk::HeartbeatAck(body)])?;
            }
            SctpChunk::HeartbeatAck(_) => {
                if self.state != SctpState::Established {
                    return Err(SctpError::NotEstablished.into());
                }
            }
            SctpChunk::Shutdown { .. } => {
                if !matches!(
                    self.state,
                    SctpState::Established | SctpState::ShutdownPending
                ) {
                    return Err(SctpError::NotEstablished.into());
                }
                self.queue_packet(self.remote_tag, vec![SctpChunk::ShutdownAck])?;
                self.abort_local();
            }
            SctpChunk::ShutdownAck | SctpChunk::Abort(_) => {
                self.abort_local();
            }
            SctpChunk::Sack(sack) => self.on_sack(now, sack)?,
            SctpChunk::ForwardTsn(fwd) => {
                if self.state != SctpState::Established {
                    return Err(SctpError::NotEstablished.into());
                }
                self.on_forward_tsn(now, fwd)?;
            }
            SctpChunk::Data(data) => {
                if self.state != SctpState::Established {
                    return Ok(());
                }
                if data.user_data.is_empty() {
                    // RFC 9260 §6.2. Empty DataChannel messages have a one-byte
                    // placeholder and a distinct PPID, so cannot reach this path.
                    let abort = self.encode_packet(
                        self.remote_tag,
                        vec![SctpChunk::no_user_data_abort(data.tsn)],
                    )?;
                    self.abort_local();
                    self.outbound.clear();
                    self.outbound.push_back(abort);
                    return Err(SctpError::NoUserData.into());
                }
                self.on_data_chunk(now, data)?;
            }
            SctpChunk::Error(_) | SctpChunk::Reconfig(_) | SctpChunk::Unknown { .. } => {}
        }
        Ok(())
    }

    fn on_sack(&mut self, now: Instant, sack: SctpSackChunk) -> WebRtcProtoResult<()> {
        if self.state != SctpState::Established {
            return Err(SctpError::NotEstablished.into());
        }
        let cum = sack.cum_tsn_ack;
        let highest_sent = self.next_tsn.wrapping_sub(1);
        if tsn_lt(highest_sent, cum) {
            return Err(SctpError::InvalidAckTsn.into());
        }
        if tsn_lt(cum, self.cum_tsn_ack_point) {
            return Ok(());
        }
        let cum_advanced = tsn_lt(self.cum_tsn_ack_point, cum);
        if cum_advanced {
            self.cum_tsn_ack_point = cum;
            if tsn_lt(self.advanced_peer_ack_point, cum) {
                self.advanced_peer_ack_point = cum;
            }
            if self
                .pending_forward_tsn
                .as_ref()
                .is_some_and(|p| tsn_le(p.new_cum_tsn, cum))
            {
                self.pending_forward_tsn = None;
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
        self.advance_and_emit_forward_tsn(now)?;
        self.resume_after_send_progress(now)
    }

    fn resume_after_send_progress(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        // A gap-acked OPEN can be waiting for one byte of ACK capacity. The peer
        // need not retransmit it, so retry before accepting more user messages.
        let received = if self.send_queue_available() > 0 {
            self.drain_ooo(now)
        } else {
            Ok(())
        };
        let pending = self.flush_pending(now);
        let sent = self.drain_unsent(now);
        received.and(pending).and(sent)
    }

    fn clear_skipped_ordered_ssn_if_past(&mut self, stream_id: u16, ssn: u16, completed: bool) {
        if self
            .skipped_ordered_ssn
            .get(&stream_id)
            .is_some_and(|&max_ssn| {
                if completed {
                    ssn_le(max_ssn, ssn)
                } else {
                    ssn_lt(max_ssn, ssn)
                }
            })
        {
            self.skipped_ordered_ssn.remove(&stream_id);
        }
    }

    fn on_forward_tsn(&mut self, now: Instant, fwd: SctpForwardTsnChunk) -> WebRtcProtoResult<()> {
        // RFC 3758 §3.6: always emit a SACK, including on duplicate FORWARD-TSN.
        let prev_pending_sack = self.pending_sack;
        self.pending_sack = true;
        let cur = self.peer_cum_tsn.unwrap_or(fwd.new_cum_tsn);
        if tsn_lt(cur, fwd.new_cum_tsn) {
            let prev_peer_cum_tsn = self.peer_cum_tsn;
            let prev_ooo_bytes = self.ooo_bytes;
            self.peer_cum_tsn = Some(fwd.new_cum_tsn);

            let drop_tsns: Vec<u32> = self
                .ooo_chunks
                .keys()
                .copied()
                .filter(|&tsn| !tsn_lt(fwd.new_cum_tsn, tsn))
                .collect();
            let mut removed_ooo = Vec::with_capacity(drop_tsns.len());
            let mut removed_bytes = 0usize;
            for tsn in drop_tsns {
                if let Some(chunk) = self.ooo_chunks.remove(&tsn) {
                    removed_bytes = removed_bytes.saturating_add(chunk.user_data.len());
                    removed_ooo.push((tsn, chunk));
                }
            }
            self.ooo_bytes = self.ooo_bytes.saturating_sub(removed_bytes);

            let mut prev_skipped_ssn: HashMap<u16, Option<u16>> = HashMap::new();
            for stream in &fwd.streams {
                if stream.stream_id >= self.negotiated_inbound_streams {
                    continue;
                }
                prev_skipped_ssn
                    .entry(stream.stream_id)
                    .or_insert_with(|| self.skipped_ordered_ssn.get(&stream.stream_id).copied());
                self.skipped_ordered_ssn
                    .entry(stream.stream_id)
                    .and_modify(|max_ssn| {
                        if ssn_lt(*max_ssn, stream.stream_seq) {
                            *max_ssn = stream.stream_seq;
                        }
                    })
                    .or_insert(stream.stream_seq);
            }

            let drop_reassembly_keys: Vec<(u16, bool)> = self
                .reassembly
                .iter()
                .filter_map(|(&key, state)| {
                    let ssn_skipped = !key.1
                        && self
                            .skipped_ordered_ssn
                            .get(&key.0)
                            .is_some_and(|&max_ssn| ssn_le(state.stream_seq, max_ssn));
                    (!tsn_lt(fwd.new_cum_tsn, state.next_tsn) || ssn_skipped).then_some(key)
                })
                .collect();
            let mut removed_reassembly = Vec::with_capacity(drop_reassembly_keys.len());
            let mut inserted_skipped_tails = Vec::with_capacity(drop_reassembly_keys.len());
            for key in drop_reassembly_keys {
                if let Some(state) = self.reassembly.remove(&key) {
                    removed_reassembly.push((key, state));
                    if self.skipped_tails.insert(key) {
                        inserted_skipped_tails.push(key);
                    }
                }
            }

            if let Err(err) = self.drain_ooo(now) {
                // Only roll back if no OOO chunk was delivered and committed yet.
                if self.peer_cum_tsn == Some(fwd.new_cum_tsn) {
                    self.pending_sack = prev_pending_sack;
                    self.peer_cum_tsn = prev_peer_cum_tsn;
                    self.ooo_bytes = prev_ooo_bytes;
                    for (tsn, chunk) in removed_ooo {
                        self.ooo_chunks.insert(tsn, chunk);
                    }
                    for (stream_id, prev) in prev_skipped_ssn {
                        match prev {
                            Some(ssn) => {
                                self.skipped_ordered_ssn.insert(stream_id, ssn);
                            }
                            None => {
                                self.skipped_ordered_ssn.remove(&stream_id);
                            }
                        }
                    }
                    for key in inserted_skipped_tails {
                        self.skipped_tails.remove(&key);
                    }
                    for (key, state) in removed_reassembly {
                        self.reassembly.insert(key, state);
                    }
                }
                return Err(err);
            }
        }
        Ok(())
    }

    fn record_rejected_data_chunk(&mut self, data: &SctpDataChunk) {
        if data.stream_id >= self.negotiated_inbound_streams {
            return;
        }
        let key = (data.stream_id, data.unordered);
        self.reassembly.remove(&key);
        if !data.ending {
            self.skipped_tails.insert(key);
        } else {
            self.skipped_tails.remove(&key);
            if !data.unordered {
                self.clear_skipped_ordered_ssn_if_past(data.stream_id, data.stream_seq, true);
            }
        }
    }

    fn drain_ooo(&mut self, now: Instant) -> WebRtcProtoResult<()> {
        let mut first_err = None;
        while let Some(cum) = self.peer_cum_tsn {
            let next = cum.wrapping_add(1);
            let Some(queued) = self.ooo_chunks.get(&next).cloned() else {
                break;
            };
            match self.deliver_ordered_chunk(now, queued.clone()) {
                Ok(()) => {}
                Err(err) if is_recoverable_data_rejection(&err) => {
                    self.record_rejected_data_chunk(&queued);
                    first_err.get_or_insert(err);
                }
                Err(err) => return Err(err),
            }
            if let Some(removed) = self.ooo_chunks.remove(&next) {
                self.ooo_bytes = self.ooo_bytes.saturating_sub(removed.user_data.len());
            }
            self.peer_cum_tsn = Some(next);
            self.pending_sack = true;
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    fn on_data_chunk(&mut self, now: Instant, data: SctpDataChunk) -> WebRtcProtoResult<()> {
        let expected = self
            .peer_cum_tsn
            .map(|c| c.wrapping_add(1))
            .unwrap_or(data.tsn);
        let prev_pending_sack = self.pending_sack;
        self.pending_sack = true;
        if tsn_lt(data.tsn, expected) {
            return Ok(());
        }
        if data.tsn == expected {
            if self.ooo_chunks.contains_key(&expected) {
                // A retransmission must consume the original queued bytes exactly once.
                return self.drain_ooo(now);
            }
            let tsn = data.tsn;
            let mut first_err = None;
            match self.deliver_ordered_chunk(now, data.clone()) {
                Ok(()) => {}
                Err(err) if is_recoverable_data_rejection(&err) => {
                    self.record_rejected_data_chunk(&data);
                    first_err.get_or_insert(err);
                }
                Err(err) => {
                    self.pending_sack = prev_pending_sack;
                    return Err(err);
                }
            }
            self.peer_cum_tsn = Some(tsn);
            if let Err(err) = self.drain_ooo(now) {
                if is_recoverable_data_rejection(&err) {
                    first_err.get_or_insert(err);
                } else {
                    return Err(err);
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
        } else if !self.ooo_chunks.contains_key(&data.tsn) {
            let ahead = data.tsn.wrapping_sub(expected.wrapping_sub(1));
            if ahead > MAX_OOO_WINDOW
                || self.ooo_chunks.len() >= MAX_OOO_CHUNKS
                || self.ooo_bytes.saturating_add(data.user_data.len()) > MAX_OOO_BYTES
            {
                self.pending_sack = prev_pending_sack;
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
        if data.stream_id >= self.negotiated_inbound_streams {
            self.queue_packet(
                self.remote_tag,
                vec![SctpChunk::invalid_stream_error(data.stream_id)],
            )?;
            return Err(SctpError::InvalidStreamId.into());
        }
        let key = (data.stream_id, data.unordered);
        let (ppid, payload, complete_ssn, is_partial_complete) = if data.beginning && data.ending {
            if data.user_data.len() as u64 > self.cfg.max_message_size {
                return Err(SctpError::MessageTooLarge.into());
            }
            (data.ppid, data.user_data, data.stream_seq, false)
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
            self.skipped_tails.remove(&key);
            if !data.unordered {
                self.clear_skipped_ordered_ssn_if_past(data.stream_id, data.stream_seq, false);
            }
            return Ok(());
        } else {
            let Some(part) = self.reassembly.get(&key) else {
                // Drop orphaned tail fragments left over after a FORWARD-TSN skip.
                if self.skipped_tails.contains(&key) {
                    if data.ending {
                        self.skipped_tails.remove(&key);
                        if !data.unordered {
                            self.clear_skipped_ordered_ssn_if_past(
                                data.stream_id,
                                data.stream_seq,
                                true,
                            );
                        }
                    }
                    return Ok(());
                }
                if !data.unordered
                    && self
                        .skipped_ordered_ssn
                        .get(&data.stream_id)
                        .is_some_and(|&max_ssn| ssn_le(data.stream_seq, max_ssn))
                {
                    if data.ending {
                        self.clear_skipped_ordered_ssn_if_past(
                            data.stream_id,
                            data.stream_seq,
                            true,
                        );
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
            if !data.ending {
                let part = self.reassembly.get_mut(&key).expect("checked above");
                part.buf.extend_from_slice(&data.user_data);
                part.next_tsn = data.tsn.wrapping_add(1);
                return Ok(());
            }
            let mut combined =
                BytesMut::with_capacity(part.buf.len().saturating_add(data.user_data.len()));
            combined.extend_from_slice(&part.buf);
            combined.extend_from_slice(&data.user_data);
            (part.ppid, combined.freeze(), part.stream_seq, true)
        };

        match ppid {
            PPID_DCEP => {
                let msg = DcepMessage::decode_exact(payload)?;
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
                        let ack = DcepMessage::Ack.encode_to_bytes()?;
                        if ack.len() > self.send_queue_available() {
                            return Err(SctpError::InflightBufferFull.into());
                        }
                        let new_frags = build_fragments(
                            self.next_msg_id,
                            data.stream_id,
                            PPID_DCEP,
                            ack,
                            false,
                            0,
                            None,
                            None,
                        );
                        let encoded = self.prepare_immediate_packets(&new_frags)?;
                        if data.beginning {
                            self.skipped_tails.remove(&key);
                        }
                        if is_partial_complete {
                            self.reassembly.remove(&key);
                        }
                        if !data.unordered {
                            self.clear_skipped_ordered_ssn_if_past(
                                data.stream_id,
                                complete_ssn,
                                true,
                            );
                        }
                        self.channels.insert(
                            data.stream_id,
                            ChannelState {
                                label: open.label.clone(),
                                protocol: open.protocol.clone(),
                                channel_type: open.channel_type,
                                reliability_param: open.reliability_parameter,
                                next_ssn: 1,
                                open: true,
                            },
                        );
                        self.next_msg_id = self.next_msg_id.wrapping_add(1);
                        self.commit_enqueue_and_drain(now, new_frags, encoded);
                        self.events.push_back(DataChannelEvent::ChannelOpened {
                            stream_id: data.stream_id,
                            label: open.label,
                            protocol: open.protocol,
                        });
                    }
                    DcepMessage::Ack => {
                        if data.beginning {
                            self.skipped_tails.remove(&key);
                        }
                        if is_partial_complete {
                            self.reassembly.remove(&key);
                        }
                        if !data.unordered {
                            self.clear_skipped_ordered_ssn_if_past(
                                data.stream_id,
                                complete_ssn,
                                true,
                            );
                        }
                    }
                }
            }
            PPID_WEBRTC_STRING | PPID_WEBRTC_STRING_EMPTY => {
                let Some(ch) = self.channels.get(&data.stream_id).filter(|c| c.open) else {
                    return Err(SctpError::UnknownStream.into());
                };
                let label = ch.label.clone();
                let protocol = ch.protocol.clone();
                let text = if ppid == PPID_WEBRTC_STRING_EMPTY {
                    String::new()
                } else {
                    String::from_utf8(payload.to_vec()).map_err(|_| SctpError::InvalidUtf8)?
                };
                if data.beginning {
                    self.skipped_tails.remove(&key);
                }
                if is_partial_complete {
                    self.reassembly.remove(&key);
                }
                if !data.unordered {
                    self.clear_skipped_ordered_ssn_if_past(data.stream_id, complete_ssn, true);
                }
                self.events
                    .push_back(DataChannelEvent::Message(DataChannelMessage {
                        stream_id: data.stream_id,
                        label,
                        protocol,
                        payload: DataChannelPayload::Text(text),
                    }));
            }
            PPID_WEBRTC_BINARY | PPID_WEBRTC_BINARY_EMPTY => {
                let Some(ch) = self.channels.get(&data.stream_id).filter(|c| c.open) else {
                    return Err(SctpError::UnknownStream.into());
                };
                let label = ch.label.clone();
                let protocol = ch.protocol.clone();
                let bin = if ppid == PPID_WEBRTC_BINARY_EMPTY {
                    Bytes::new()
                } else {
                    payload
                };
                if data.beginning {
                    self.skipped_tails.remove(&key);
                }
                if is_partial_complete {
                    self.reassembly.remove(&key);
                }
                if !data.unordered {
                    self.clear_skipped_ordered_ssn_if_past(data.stream_id, complete_ssn, true);
                }
                self.events
                    .push_back(DataChannelEvent::Message(DataChannelMessage {
                        stream_id: data.stream_id,
                        label,
                        protocol,
                        payload: DataChannelPayload::Binary(bin),
                    }));
            }
            _ => {
                if data.beginning {
                    self.skipped_tails.remove(&key);
                }
                if is_partial_complete {
                    self.reassembly.remove(&key);
                }
                if !data.unordered {
                    self.clear_skipped_ordered_ssn_if_past(data.stream_id, complete_ssn, true);
                }
            }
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
        // Advertise the earliest gaps that fit our wire limit (RFC 9260 §6.2).
        gap_ack_blocks.truncate(webrtc_formats::sctp::MAX_SCTP_GAP_BLOCKS);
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

    fn encode_packet(&self, vtag: u32, chunks: Vec<SctpChunk>) -> WebRtcProtoResult<Bytes> {
        let pkt = SctpPacket {
            src_port: self.cfg.local_port,
            dst_port: self.cfg.remote_port,
            verification_tag: vtag,
            checksum: 0,
            chunks,
        };
        Ok(pkt.encode_with_checksum()?)
    }

    fn queue_packet(&mut self, vtag: u32, chunks: Vec<SctpChunk>) -> WebRtcProtoResult<()> {
        let raw = self.encode_packet(vtag, chunks)?;
        self.outbound.push_back(raw);
        Ok(())
    }
}

fn reliability_for_channel(ch: &ChannelState) -> (Option<u32>, Option<Duration>) {
    match ch.channel_type {
        DcepChannelType::PartialReliableRexmit
        | DcepChannelType::PartialReliableRexmitUnordered => (Some(ch.reliability_param), None),
        DcepChannelType::PartialReliableTimed | DcepChannelType::PartialReliableTimedUnordered => (
            None,
            Some(Duration::from_millis(u64::from(ch.reliability_param))),
        ),
        _ => (None, None),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_fragments(
    msg_id: u64,
    stream_id: u16,
    ppid: u32,
    data: Bytes,
    unordered: bool,
    stream_seq: u16,
    max_retransmits: Option<u32>,
    max_lifetime: Option<Duration>,
) -> Vec<UnsentDataChunk> {
    let total = data.len().max(1);
    let num_frags = total.div_ceil(MAX_CHUNK_USER_DATA);
    let mut frags = Vec::with_capacity(num_frags);
    for i in 0..num_frags {
        let start = i * MAX_CHUNK_USER_DATA;
        let end = (start + MAX_CHUNK_USER_DATA).min(data.len());
        frags.push(UnsentDataChunk {
            msg_id,
            unordered,
            beginning: i == 0,
            ending: i + 1 == num_frags,
            stream_id,
            stream_seq,
            ppid,
            user_data: data.slice(start..end),
            max_retransmits,
            max_lifetime,
        });
    }
    frags
}

fn payload_ppid_and_bytes(payload: &DataChannelPayload) -> (u32, Bytes) {
    match payload {
        DataChannelPayload::Text(s) if s.is_empty() => {
            (PPID_WEBRTC_STRING_EMPTY, Bytes::from_static(&[0]))
        }
        DataChannelPayload::Text(s) => (PPID_WEBRTC_STRING, Bytes::copy_from_slice(s.as_bytes())),
        DataChannelPayload::Binary(b) if b.is_empty() => {
            (PPID_WEBRTC_BINARY_EMPTY, Bytes::from_static(&[0]))
        }
        DataChannelPayload::Binary(b) => (PPID_WEBRTC_BINARY, b.clone()),
    }
}

#[inline]
fn pending_entry_bytes(label: &str, protocol: &str, payload: &DataChannelPayload) -> usize {
    let payload_len = match payload {
        DataChannelPayload::Text(s) => s.len(),
        DataChannelPayload::Binary(b) => b.len(),
    };
    label
        .len()
        .saturating_add(protocol.len())
        .saturating_add(payload_len)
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
fn payload_wire_len(payload: &DataChannelPayload) -> usize {
    match payload {
        DataChannelPayload::Text(s) => s.len().max(1),
        DataChannelPayload::Binary(b) => b.len().max(1),
    }
}

#[inline]
fn ssn_lt(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) < 0
}

#[inline]
fn ssn_le(a: u16, b: u16) -> bool {
    a == b || ssn_lt(a, b)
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
        client.on_sack(t0, sack).unwrap();
        assert_eq!(client.sent_chunks.len(), 3);
        assert!(client.sent_chunks.values().all(|s| s.gap_acked));

        // Renege gap ack via SACK with empty gap list -> chunks become eligible for retransmit again.
        client
            .on_sack(
                t0,
                SctpSackChunk {
                    cum_tsn_ack: u32::MAX - 1,
                    a_rwnd: DEFAULT_RWND,
                    gap_ack_blocks: vec![],
                    dup_tsns: Vec::new(),
                },
            )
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
            .on_sack(
                t1,
                SctpSackChunk {
                    cum_tsn_ack: rel_tsn,
                    a_rwnd: DEFAULT_RWND,
                    gap_ack_blocks: vec![],
                    dup_tsns: vec![],
                },
            )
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
        server
            .on_forward_tsn(
                t0,
                SctpForwardTsnChunk {
                    new_cum_tsn: base_tsn.wrapping_add(2),
                    streams: vec![SctpForwardTsnStream {
                        stream_id: 0,
                        stream_seq: 0,
                    }],
                },
            )
            .unwrap();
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

    #[test]
    fn large_message_succeeds_on_fresh_cwnd_and_after_rto_including_flush_pending() {
        let t0 = Instant::now();
        let (mut client, mut server) = establish_pair(t0);
        let sid = client
            .open_channel(t0, "bulk", "", DcepChannelType::Reliable, 0)
            .unwrap();
        for _ in 0..6 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }

        // Fresh association paces chunks to current cwnd (INITIAL_CWND + 1 SACK from open_channel).
        let payload = Bytes::from((0..16_384).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let cwnd_before = client.cwnd;
        assert_eq!(cwnd_before, INITIAL_CWND + MAX_CHUNK_USER_DATA);
        client.send_binary(t0, sid, payload.clone()).unwrap();
        assert!(client.inflight_bytes <= cwnd_before);
        assert!(client.unsent_bytes > 0);
        for _ in 0..40 {
            let moved_c = pump(&mut client, &mut server, t0);
            let moved_s = pump(&mut server, &mut client, t0);
            if !moved_c && !moved_s {
                break;
            }
        }
        let mut received = Vec::new();
        while let Some(ev) = server.pop_event() {
            if let DataChannelEvent::Message(msg) = ev
                && let DataChannelPayload::Binary(b) = msg.payload
            {
                received.push(b);
            }
        }
        assert_eq!(received, vec![payload.clone()]);

        // Force RTOs (cwnd halves down to 1 KiB), then verify a 16 KiB send AND flush_pending both succeed.
        let cwnd_before_rto = client.cwnd;
        client.send_text(t0, sid, "trigger-rto").unwrap();
        client.outbound.clear();
        let t1 = t0 + DEFAULT_RTO + Duration::from_millis(10);
        client.handle_timeout(t1).unwrap();
        assert_eq!(client.cwnd, (cwnd_before_rto / 2).max(MAX_CHUNK_USER_DATA));
        client.cwnd = MAX_CHUNK_USER_DATA;
        for _ in 0..6 {
            pump(&mut client, &mut server, t1);
            pump(&mut server, &mut client, t1);
        }

        client.send_binary(t1, sid, payload.clone()).unwrap();
        client.pending_messages.push_back((
            "bulk".into(),
            String::new(),
            DataChannelPayload::Binary(payload.clone()),
        ));
        client.pending_bytes =
            pending_entry_bytes("bulk", "", &DataChannelPayload::Binary(payload.clone()));
        client.flush_pending(t1).unwrap();
        assert!(client.pending_messages.is_empty());
        assert_eq!(client.pending_bytes, 0);

        for _ in 0..80 {
            let moved_c = pump(&mut client, &mut server, t1);
            let moved_s = pump(&mut server, &mut client, t1);
            if !moved_c && !moved_s {
                break;
            }
        }
        let mut received2 = Vec::new();
        while let Some(ev) = server.pop_event() {
            if let DataChannelEvent::Message(msg) = ev
                && let DataChannelPayload::Binary(b) = msg.payload
            {
                received2.push(b);
            }
        }
        assert_eq!(received2, vec![payload.clone(), payload]);
    }

    #[test]
    fn non_established_chunks_and_future_sack_are_rejected() {
        let t0 = Instant::now();
        let mut engine = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, false));
        engine.remote_tag = 42;
        for chunk in [
            SctpChunk::Sack(SctpSackChunk {
                cum_tsn_ack: engine.next_tsn.wrapping_sub(1),
                a_rwnd: DEFAULT_RWND,
                gap_ack_blocks: vec![],
                dup_tsns: vec![],
            }),
            SctpChunk::ForwardTsn(SctpForwardTsnChunk {
                new_cum_tsn: engine.next_tsn,
                streams: vec![],
            }),
            SctpChunk::Heartbeat(Bytes::from_static(b"hb")),
            SctpChunk::Shutdown {
                cum_tsn_ack: engine.next_tsn,
            },
        ] {
            let pkt = SctpPacket {
                src_port: 5000,
                dst_port: 5000,
                verification_tag: engine.local_tag,
                checksum: 0,
                chunks: vec![chunk],
            }
            .encode_with_checksum()
            .unwrap();
            assert!(matches!(
                engine.handle_packet(t0, &pkt),
                Err(WebRtcProtoError::Sctp(SctpError::NotEstablished))
            ));
        }

        // In Established state, future cum_tsn_ack >= next_tsn must be rejected (including wraparound).
        let (mut client, mut server) = establish_pair(t0);
        let future_cum = client.next_tsn;
        let bad_sack = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: client.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::Sack(SctpSackChunk {
                cum_tsn_ack: future_cum,
                a_rwnd: DEFAULT_RWND,
                gap_ack_blocks: vec![],
                dup_tsns: vec![],
            })],
        }
        .encode_with_checksum()
        .unwrap();
        assert!(matches!(
            client.handle_packet(t0, &bad_sack),
            Err(WebRtcProtoError::Sctp(SctpError::InvalidAckTsn))
        ));

        // Shutdown in Established emits SHUTDOWN-ACK and clears association state.
        let shutdown = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: server.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::Shutdown {
                cum_tsn_ack: server.cum_tsn_ack_point,
            }],
        }
        .encode_with_checksum()
        .unwrap();
        server.handle_packet(t0, &shutdown).unwrap();
        assert_eq!(server.state(), SctpState::Closed);
        assert!(server.sent_chunks.is_empty() && server.ooo_chunks.is_empty());
        let ack = SctpPacket::decode_exact(server.pop_outgoing().unwrap()).unwrap();
        assert!(matches!(ack.chunks.as_slice(), [SctpChunk::ShutdownAck]));
    }

    #[test]
    fn lost_forward_tsn_retransmits_unblocks_peer_and_drains_ooo_skipping_lost_begin() {
        let t0 = Instant::now();
        let (mut client, mut server) = establish_pair(t0);
        let sid = client
            .open_channel(t0, "pr", "", DcepChannelType::PartialReliableRexmit, 0)
            .unwrap();
        let rel = client
            .open_channel(t0, "rel", "", DcepChannelType::Reliable, 0)
            .unwrap();
        for _ in 0..8 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }

        // Send a 2-fragment PR-SCTP message (tsn0 B=1,E=0; tsn1 B=0,E=1) + a reliable message (tsn2).
        let big = "a".repeat(MAX_CHUNK_USER_DATA + 100);
        client.send_text(t0, sid, &big).unwrap();
        client.send_text(t0, rel, "after-skip").unwrap();
        let _dropped_f0 = client.pop_outgoing().unwrap();
        let f1 = client.pop_outgoing().unwrap();
        let msg_after = client.pop_outgoing().unwrap();

        // Receive f1 (continuation tail) and msg_after out of order (f0 is lost).
        server.handle_packet(t0, &f1).unwrap();
        server.handle_packet(t0, &msg_after).unwrap();
        while server.pop_outgoing().is_some() {}

        // Trigger timeout on client -> emits FORWARD-TSN covering both fragments of `big`.
        let t1 = t0 + DEFAULT_RTO + Duration::from_millis(10);
        client.handle_timeout(t1).unwrap();
        let first_fwd = SctpPacket::decode_exact(client.pop_outgoing().unwrap()).unwrap();
        assert!(matches!(
            first_fwd.chunks.as_slice(),
            [SctpChunk::ForwardTsn(_)]
        ));
        // Drop both the first FORWARD-TSN and any concurrent DATA retransmission at t1.
        while client.pop_outgoing().is_some() {}
        assert!(client.pending_forward_tsn.is_some());
        assert_eq!(client.next_timeout(), Some(t1 + DEFAULT_RTO));

        // Second timeout retransmits FORWARD-TSN and unblocks server!
        let t2 = client.next_timeout().unwrap();
        client.handle_timeout(t2).unwrap();
        let retx_fwd = client.pop_outgoing().unwrap();
        let parsed = SctpPacket::decode_exact(retx_fwd.clone()).unwrap();
        assert!(matches!(
            parsed.chunks.as_slice(),
            [SctpChunk::ForwardTsn(_)]
        ));

        // Server processes retransmitted FORWARD-TSN, drains ooo_chunks immediately, delivers "after-skip",
        // and emits SACK.
        server.handle_packet(t2, &retx_fwd).unwrap();
        let mut got_after = false;
        while let Some(ev) = server.pop_event() {
            if let DataChannelEvent::Message(m) = ev
                && m.payload == DataChannelPayload::Text("after-skip".into())
            {
                got_after = true;
            }
        }
        assert!(
            got_after,
            "expected FORWARD-TSN to immediately drain ready ooo_chunks"
        );
        let sack = server.pop_outgoing().unwrap();
        client.handle_packet(t2, &sack).unwrap();
        assert!(client.pending_forward_tsn.is_none());

        // Duplicate FORWARD-TSN must still emit a SACK.
        server.handle_packet(t2, &retx_fwd).unwrap();
        let dup_sack = SctpPacket::decode_exact(server.pop_outgoing().unwrap()).unwrap();
        assert!(matches!(dup_sack.chunks.as_slice(), [SctpChunk::Sack(_)]));

        // Skipped B=1 fragment head (where B=1 was never seen) must not cause UnexpectedContinuation.
        let base_tsn = server.peer_cum_tsn.unwrap();
        server
            .on_forward_tsn(
                t2,
                SctpForwardTsnChunk {
                    new_cum_tsn: base_tsn.wrapping_add(1),
                    streams: vec![SctpForwardTsnStream {
                        stream_id: sid,
                        stream_seq: 5,
                    }],
                },
            )
            .unwrap();
        let orphan_tail_pkt = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: server.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::Data(SctpDataChunk {
                unordered: false,
                beginning: false,
                ending: true,
                tsn: base_tsn.wrapping_add(2),
                stream_id: sid,
                stream_seq: 5,
                ppid: PPID_WEBRTC_STRING,
                user_data: Bytes::from_static(b"tail-without-begin"),
            })],
        }
        .encode_with_checksum()
        .unwrap();
        server.handle_packet(t2, &orphan_tail_pkt).unwrap();

        // Far-future TSN (> u16::MAX ahead) must be rejected by receive window bound.
        let far_future = SctpDataChunk {
            unordered: false,
            beginning: true,
            ending: true,
            tsn: server
                .peer_cum_tsn
                .unwrap()
                .wrapping_add(u32::from(u16::MAX) + 5),
            stream_id: sid,
            stream_seq: 6,
            ppid: PPID_WEBRTC_STRING,
            user_data: Bytes::from_static(b"far"),
        };
        assert!(matches!(
            server.on_data_chunk(t2, far_future),
            Err(WebRtcProtoError::Sctp(SctpError::OutOfOrderQueueFull))
        ));
    }

    #[test]
    fn skipped_ordered_ssn_cleared_on_progress_survives_i16_wraparound() {
        let t0 = Instant::now();
        let (mut client, mut server) = establish_pair(t0);
        let sid = client
            .open_channel(t0, "ord", "", DcepChannelType::Reliable, 0)
            .unwrap();
        let other_sid = client
            .open_channel(t0, "other", "", DcepChannelType::Reliable, 0)
            .unwrap();
        for _ in 0..8 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }

        // Case 1: Fresh B=1, E=0 with stream_seq > max_skipped clears skipped_ordered_ssn immediately.
        let base = server.peer_cum_tsn.unwrap();
        server
            .on_forward_tsn(
                t0,
                SctpForwardTsnChunk {
                    new_cum_tsn: base.wrapping_add(1),
                    streams: vec![SctpForwardTsnStream {
                        stream_id: sid,
                        stream_seq: 10,
                    }],
                },
            )
            .unwrap();
        assert_eq!(server.skipped_ordered_ssn.get(&sid), Some(&10));
        server
            .on_data_chunk(
                t0,
                SctpDataChunk {
                    unordered: false,
                    beginning: true,
                    ending: false,
                    tsn: base.wrapping_add(2),
                    stream_id: sid,
                    stream_seq: 11,
                    ppid: PPID_WEBRTC_STRING,
                    user_data: Bytes::from_static(b"hel"),
                },
            )
            .unwrap();
        assert!(!server.skipped_ordered_ssn.contains_key(&sid));
        server
            .on_data_chunk(
                t0,
                SctpDataChunk {
                    unordered: false,
                    beginning: false,
                    ending: true,
                    tsn: base.wrapping_add(3),
                    stream_id: sid,
                    stream_seq: 11,
                    ppid: PPID_WEBRTC_STRING,
                    user_data: Bytes::from_static(b"lo"),
                },
            )
            .unwrap();

        // Case 2: Completing/skipping an orphaned tail at max_skipped clears skipped_ordered_ssn.
        let base2 = server.peer_cum_tsn.unwrap();
        server
            .on_forward_tsn(
                t0,
                SctpForwardTsnChunk {
                    new_cum_tsn: base2.wrapping_add(1),
                    streams: vec![SctpForwardTsnStream {
                        stream_id: sid,
                        stream_seq: 12,
                    }],
                },
            )
            .unwrap();
        assert_eq!(server.skipped_ordered_ssn.get(&sid), Some(&12));
        server
            .on_data_chunk(
                t0,
                SctpDataChunk {
                    unordered: false,
                    beginning: false,
                    ending: true,
                    tsn: base2.wrapping_add(2),
                    stream_id: sid,
                    stream_seq: 12,
                    ppid: PPID_WEBRTC_STRING,
                    user_data: Bytes::from_static(b"tail"),
                },
            )
            .unwrap();
        assert!(!server.skipped_ordered_ssn.contains_key(&sid));

        // Case 3: Skip max_skipped=20, advance past 20 + 32_768 (wrapping across i16::MAX),
        // then send FORWARD-TSN on a different stream while a multi-fragment ordered message
        // is in progress on `sid`; the live reassembly buffer must survive and deliver intact.
        let max_skipped = 20u16;
        let wrap_ssn = max_skipped.wrapping_add(32_768);
        assert!(ssn_le(wrap_ssn, max_skipped));
        let mut tsn = server.peer_cum_tsn.unwrap().wrapping_add(1);
        server
            .on_forward_tsn(
                t0,
                SctpForwardTsnChunk {
                    new_cum_tsn: tsn,
                    streams: vec![SctpForwardTsnStream {
                        stream_id: sid,
                        stream_seq: max_skipped,
                    }],
                },
            )
            .unwrap();
        tsn = tsn.wrapping_add(1);
        for ssn in (max_skipped + 1)..wrap_ssn {
            server
                .on_data_chunk(
                    t0,
                    SctpDataChunk {
                        unordered: false,
                        beginning: true,
                        ending: true,
                        tsn,
                        stream_id: sid,
                        stream_seq: ssn,
                        ppid: PPID_WEBRTC_STRING,
                        user_data: Bytes::from_static(b"x"),
                    },
                )
                .unwrap();
            tsn = tsn.wrapping_add(1);
            server.events.clear();
        }
        assert!(!server.skipped_ordered_ssn.contains_key(&sid));

        // Place a live partial reassembly for `wrap_ssn` whose `next_tsn` is ahead of the
        // cross-stream FORWARD-TSN `new_cum_tsn`, isolating the SSN check directly.
        let fwd_cum = tsn;
        let final_tsn = tsn.wrapping_add(1);
        server.reassembly.insert(
            (sid, false),
            PartialReassembly {
                ppid: PPID_WEBRTC_STRING,
                stream_seq: wrap_ssn,
                buf: BytesMut::from(&b"live-part1-"[..]),
                next_tsn: final_tsn,
                started_at: t0,
            },
        );
        server
            .on_forward_tsn(
                t0,
                SctpForwardTsnChunk {
                    new_cum_tsn: fwd_cum,
                    streams: vec![SctpForwardTsnStream {
                        stream_id: other_sid,
                        stream_seq: 0,
                    }],
                },
            )
            .unwrap();
        assert!(
            server.reassembly.contains_key(&(sid, false)),
            "stale skipped_ordered_ssn must not drop live reassembly after i16 wraparound"
        );
        server
            .on_data_chunk(
                t0,
                SctpDataChunk {
                    unordered: false,
                    beginning: false,
                    ending: true,
                    tsn: final_tsn,
                    stream_id: sid,
                    stream_seq: wrap_ssn,
                    ppid: PPID_WEBRTC_STRING,
                    user_data: Bytes::from_static(b"part2"),
                },
            )
            .unwrap();
        assert!(matches!(
            server.pop_event(),
            Some(DataChannelEvent::Message(msg))
                if msg.stream_id == sid
                    && msg.payload == DataChannelPayload::Text("live-part1-part2".into())
        ));
    }

    #[test]
    fn error_paths_keep_sctp_state_atomic() {
        let t0 = Instant::now();
        let (mut client, mut server) = establish_pair(t0);
        let sid = client
            .open_channel(t0, "ok", "", DcepChannelType::Reliable, 0)
            .unwrap();
        for _ in 0..6 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }

        // open_channel and send_or_queue failing with InflightBufferFull must not mutate channel/SSN/event state.
        let prev_sid = client.next_local_stream_id;
        let prev_channels = client.channels.len();
        let prev_msg_id = client.next_msg_id;
        let prev_events = client.events.len();
        let prev_inflight = client.inflight_bytes;
        client.inflight_bytes = MAX_SEND_QUEUE_BYTES;
        assert!(matches!(
            client.open_channel(t0, "fail", "", DcepChannelType::Reliable, 0),
            Err(WebRtcProtoError::Sctp(SctpError::InflightBufferFull))
        ));
        assert!(matches!(
            client.send_or_queue(t0, "fail2", "", DataChannelPayload::Text("payload".into())),
            Err(WebRtcProtoError::Sctp(SctpError::InflightBufferFull))
        ));
        assert_eq!(client.next_local_stream_id, prev_sid);
        assert_eq!(client.channels.len(), prev_channels);
        assert_eq!(client.next_msg_id, prev_msg_id);
        assert_eq!(client.events.len(), prev_events);
        client.inflight_bytes = prev_inflight;

        // on_forward_tsn rolls back completely if the first OOO chunk fails to deliver.
        let base = server.peer_cum_tsn.unwrap();
        let dropped_chunk = SctpDataChunk {
            unordered: false,
            beginning: true,
            ending: true,
            tsn: base.wrapping_add(1),
            stream_id: sid,
            stream_seq: 0,
            ppid: PPID_WEBRTC_STRING,
            user_data: Bytes::from_static(b"drop"),
        };
        let open_ch4 = DcepMessage::Open(DataChannelOpen {
            channel_type: DcepChannelType::Reliable,
            priority: 256,
            reliability_parameter: 0,
            label: "ch4".into(),
            protocol: String::new(),
        })
        .encode_to_bytes()
        .unwrap();
        let bad_ooo = SctpDataChunk {
            unordered: false,
            beginning: true,
            ending: true,
            tsn: base.wrapping_add(2),
            stream_id: 4, // valid peer stream parity -> fails with InflightBufferFull when sending ACK
            stream_seq: 0,
            ppid: PPID_DCEP,
            user_data: open_ch4,
        };
        let prev_srv_inflight = server.inflight_bytes;
        server.inflight_bytes = MAX_SEND_QUEUE_BYTES;
        server.ooo_bytes = dropped_chunk.user_data.len() + bad_ooo.user_data.len();
        server
            .ooo_chunks
            .insert(dropped_chunk.tsn, dropped_chunk.clone());
        server.ooo_chunks.insert(bad_ooo.tsn, bad_ooo.clone());
        server.reassembly.insert(
            (sid, false),
            PartialReassembly {
                ppid: PPID_WEBRTC_STRING,
                stream_seq: 0,
                buf: BytesMut::from(&b"partial"[..]),
                next_tsn: base.wrapping_add(1),
                started_at: t0,
            },
        );
        server.pending_sack = false;

        assert!(matches!(
            server.on_forward_tsn(
                t0,
                SctpForwardTsnChunk {
                    new_cum_tsn: base.wrapping_add(1),
                    streams: vec![SctpForwardTsnStream {
                        stream_id: sid,
                        stream_seq: 0,
                    }],
                },
            ),
            Err(WebRtcProtoError::Sctp(SctpError::InflightBufferFull))
        ));
        assert_eq!(server.peer_cum_tsn, Some(base));
        assert_eq!(server.ooo_chunks.len(), 2);
        assert_eq!(
            server.ooo_bytes,
            dropped_chunk.user_data.len() + bad_ooo.user_data.len()
        );
        assert!(server.reassembly.contains_key(&(sid, false)));
        assert!(!server.skipped_ordered_ssn.contains_key(&sid));
        assert!(!server.skipped_tails.contains(&(sid, false)));
        assert!(!server.pending_sack);

        // drain_ooo peeks before popping: on failure, the failing chunk remains in ooo_chunks with exact ooo_bytes,
        // while any earlier valid chunk stays committed.
        server.ooo_chunks.clear();
        server.reassembly.clear();
        server.events.clear();
        let good_ooo = SctpDataChunk {
            unordered: false,
            beginning: true,
            ending: true,
            tsn: base.wrapping_add(1),
            stream_id: sid,
            stream_seq: 0,
            ppid: PPID_WEBRTC_STRING,
            user_data: Bytes::from_static(b"good"),
        };
        server.ooo_bytes = good_ooo.user_data.len() + bad_ooo.user_data.len();
        server.ooo_chunks.insert(good_ooo.tsn, good_ooo.clone());
        server.ooo_chunks.insert(bad_ooo.tsn, bad_ooo.clone());
        assert!(matches!(
            server.drain_ooo(t0),
            Err(WebRtcProtoError::Sctp(SctpError::InflightBufferFull))
        ));
        assert_eq!(server.peer_cum_tsn, Some(base.wrapping_add(1)));
        assert_eq!(server.ooo_chunks.len(), 1);
        assert!(server.ooo_chunks.contains_key(&bad_ooo.tsn));
        assert_eq!(server.ooo_bytes, bad_ooo.user_data.len());
        assert!(matches!(
            server.pop_event(),
            Some(DataChannelEvent::Message(msg))
                if msg.payload == DataChannelPayload::Text("good".into())
        ));
        server.inflight_bytes = prev_srv_inflight;
        server.pending_sack = false;
        server
            .on_sack(
                t0,
                SctpSackChunk {
                    cum_tsn_ack: server.next_tsn.wrapping_sub(1),
                    a_rwnd: DEFAULT_RWND,
                    gap_ack_blocks: vec![],
                    dup_tsns: vec![],
                },
            )
            .unwrap();
        assert!(server.ooo_chunks.is_empty());
        assert_eq!(server.ooo_bytes, 0);
        assert_eq!(server.channel_by_label("ch4"), Some(4));
        assert_eq!(server.peer_cum_tsn, Some(base.wrapping_add(2)));
        assert!(server.pending_sack);
    }

    #[test]
    fn pending_messages_tracks_label_protocol_and_flush_skips_permanent_failures() {
        let t0 = Instant::now();
        let mut hs_client = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, true));
        let label = "l".repeat(20_000);
        let protocol = "p".repeat(20_000);
        let payload = DataChannelPayload::Binary(Bytes::from(vec![7u8; 30_000]));
        assert!(
            !hs_client
                .send_or_queue(t0, &label, &protocol, payload)
                .unwrap(),
            "label + protocol + payload exceeds MAX_PENDING_MESSAGE_BYTES"
        );
        assert_eq!(hs_client.pending_bytes, 0);
        assert!(hs_client.pending_messages.is_empty());

        let small_payload = DataChannelPayload::Binary(Bytes::from(vec![1u8; 10]));
        assert!(
            hs_client
                .send_or_queue(t0, "lbl", "proto", small_payload.clone())
                .unwrap()
        );
        assert_eq!(hs_client.pending_bytes, "lbl".len() + "proto".len() + 10);

        // Permanent open_len + wire_len > MAX_SEND_QUEUE_BYTES must emit error without blocking subsequent valid msg.
        let mut cfg = SctpConfig::new(5000, 5000, true);
        cfg.max_message_size = HARD_MAX_MESSAGE_SIZE;
        cfg.max_channels = 2;
        let mut client = SctpDataChannelEngine::new(cfg);
        let mut server = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, false));
        client.connect(t0).unwrap();
        for _ in 0..8 {
            if !pump(&mut client, &mut server, t0) && !pump(&mut server, &mut client, t0) {
                break;
            }
        }
        assert!(client.is_established() && server.is_established());

        let oversize = DataChannelPayload::Binary(Bytes::from(vec![9u8; MAX_SEND_QUEUE_BYTES]));
        let valid = DataChannelPayload::Text("after-oversize".into());
        client.pending_messages.clear();
        client
            .pending_messages
            .push_back(("too-big".into(), String::new(), oversize.clone()));
        client
            .pending_messages
            .push_back(("ok-ch".into(), String::new(), valid.clone()));
        client.pending_bytes = pending_entry_bytes("too-big", "", &oversize)
            + pending_entry_bytes("ok-ch", "", &valid);
        assert!(matches!(
            client.flush_pending(t0),
            Err(WebRtcProtoError::Sctp(SctpError::MessageTooLarge))
        ));
        assert!(client.pending_messages.is_empty());
        assert_eq!(client.pending_bytes, 0);
        for _ in 0..8 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }
        let mut got_valid = false;
        while let Some(ev) = server.pop_event() {
            if let DataChannelEvent::Message(msg) = ev
                && msg.payload == valid
            {
                got_valid = true;
            }
        }
        assert!(got_valid, "valid message behind oversize entry must flush");

        // Channel limit reached on a new channel must emit error without blocking an existing open channel.
        let _ch2 = client
            .open_channel(t0, "second", "", DcepChannelType::Reliable, 0)
            .unwrap();
        for _ in 0..8 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }
        let blocked = DataChannelPayload::Text("new-ch-msg".into());
        let on_existing = DataChannelPayload::Text("existing-ok".into());
        client
            .pending_messages
            .push_back(("third".into(), String::new(), blocked.clone()));
        client
            .pending_messages
            .push_back(("ok-ch".into(), String::new(), on_existing.clone()));
        client.pending_bytes = pending_entry_bytes("third", "", &blocked)
            + pending_entry_bytes("ok-ch", "", &on_existing);
        assert!(matches!(
            client.flush_pending(t0),
            Err(WebRtcProtoError::Sctp(SctpError::ChannelLimitReached))
        ));
        assert!(client.pending_messages.is_empty());
        assert_eq!(client.pending_bytes, 0);
        for _ in 0..8 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }
        let mut got_existing = false;
        while let Some(ev) = server.pop_event() {
            if let DataChannelEvent::Message(msg) = ev
                && msg.payload == on_existing
            {
                got_existing = true;
            }
        }
        assert!(
            got_existing,
            "existing channel message must flush past channel-limit error"
        );

        // Transient full send buffer breaks without dropping queued messages so they flush later.
        let saved_inflight = client.inflight_bytes;
        client.inflight_bytes = MAX_SEND_QUEUE_BYTES - 4;
        let transient_big = DataChannelPayload::Binary(Bytes::from(vec![2u8; 16]));
        let transient_small = DataChannelPayload::Binary(Bytes::from(vec![3u8; 2]));
        client
            .pending_messages
            .push_back(("ok-ch".into(), String::new(), transient_big.clone()));
        client
            .pending_messages
            .push_back(("ok-ch".into(), String::new(), transient_small.clone()));
        client.pending_bytes = pending_entry_bytes("ok-ch", "", &transient_big)
            + pending_entry_bytes("ok-ch", "", &transient_small);
        client.flush_pending(t0).unwrap();
        assert_eq!(client.pending_messages.len(), 2);
        client.inflight_bytes = saved_inflight;
        client.flush_pending(t0).unwrap();
        assert!(client.pending_messages.is_empty());
        assert_eq!(client.pending_bytes, 0);
    }

    #[test]
    fn empty_data_aborts_the_association_with_the_offending_tsn() {
        let now = Instant::now();
        let (_, mut server) = establish_pair(now);
        let tsn = 0x12345678;
        let packet = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: server.local_tag,
            checksum: 0,
            chunks: vec![SctpChunk::Data(SctpDataChunk {
                tsn,
                stream_id: 0,
                stream_seq: 0,
                ppid: PPID_WEBRTC_BINARY,
                unordered: false,
                beginning: true,
                ending: true,
                user_data: Bytes::new(),
            })],
        }
        .encode_with_checksum()
        .unwrap();
        assert!(matches!(
            server.handle_packet(now, &packet),
            Err(WebRtcProtoError::Sctp(SctpError::NoUserData))
        ));
        assert_eq!(server.state, SctpState::Closed);
        let abort = SctpPacket::decode_exact(server.pop_outgoing().unwrap()).unwrap();
        assert!(
            matches!(abort.chunks.as_slice(), [SctpChunk::Abort(b)] if b.as_ref() == [0, 9, 0, 8, 0x12, 0x34, 0x56, 0x78])
        );
        assert!(server.pop_outgoing().is_none());
    }

    #[test]
    fn recoverable_ordered_data_rejections_advance_cum_tsn_and_sack_without_wedging_other_channels()
    {
        let t0 = Instant::now();
        let mut client = SctpDataChannelEngine::new(SctpConfig::new(5000, 5000, true));
        let mut server_cfg = SctpConfig::new(5000, 5000, false);
        server_cfg.max_message_size = 16;
        let mut server = SctpDataChannelEngine::new(server_cfg);
        client.connect(t0).unwrap();
        for _ in 0..8 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }
        client
            .send_or_queue(t0, "ch0", "", DataChannelPayload::Text("init0".into()))
            .unwrap();
        client
            .send_or_queue(t0, "ch2", "", DataChannelPayload::Text("init2".into()))
            .unwrap();
        for _ in 0..8 {
            pump(&mut client, &mut server, t0);
            pump(&mut server, &mut client, t0);
        }
        while server.pop_event().is_some() {}
        while server.pop_outgoing().is_some() {}

        let server_tag = server.local_tag;
        let make_pkt = |tsn: u32, sid: u16, ssn: u16, b: bool, e: bool, ppid: u32, body: &[u8]| {
            SctpPacket {
                src_port: 5000,
                dst_port: 5000,
                verification_tag: server_tag,
                checksum: 0,
                chunks: vec![SctpChunk::Data(SctpDataChunk {
                    tsn,
                    stream_id: sid,
                    stream_seq: ssn,
                    ppid,
                    unordered: false,
                    beginning: b,
                    ending: e,
                    user_data: Bytes::copy_from_slice(body),
                })],
            }
            .encode_with_checksum()
            .unwrap()
        };

        let mut next_tsn = server.peer_cum_tsn.unwrap().wrapping_add(1);

        // The invalid SID is acknowledged and discarded without allocating stream state.
        let invalid_sid = server.negotiated_inbound_streams;
        let invalid = make_pkt(
            next_tsn,
            invalid_sid,
            0,
            true,
            false,
            PPID_WEBRTC_STRING,
            b"x",
        );
        assert!(matches!(
            server.handle_packet(t0, &invalid),
            Err(WebRtcProtoError::Sctp(SctpError::InvalidStreamId))
        ));
        assert!(!server.skipped_tails.contains(&(invalid_sid, false)));
        let cause = SctpPacket::decode_exact(server.pop_outgoing().unwrap()).unwrap();
        let [hi, lo] = invalid_sid.to_be_bytes();
        assert!(
            matches!(cause.chunks.as_slice(), [SctpChunk::Error(body)] if body.as_ref() == [0, 1, 0, 8, hi, lo, 0, 0])
        );
        let sack = SctpPacket::decode_exact(server.pop_outgoing().unwrap()).unwrap();
        assert!(
            matches!(sack.chunks.as_slice(), [SctpChunk::Sack(s)] if s.cum_tsn_ack == next_tsn)
        );
        next_tsn = next_tsn.wrapping_add(1);

        // 1. Oversize single-chunk message on stream 2 returns Err yet advances cum_tsn and emits SACK.
        let bad_single = make_pkt(next_tsn, 2, 2, true, true, PPID_WEBRTC_BINARY, &[0xAA; 32]);
        let err = server.handle_packet(t0, &bad_single).unwrap_err();
        assert!(matches!(
            err,
            WebRtcProtoError::Sctp(SctpError::MessageTooLarge)
        ));
        assert_eq!(server.peer_cum_tsn, Some(next_tsn));
        let sack = SctpPacket::decode_exact(server.pop_outgoing().expect("expected SACK")).unwrap();
        assert!(matches!(
            sack.chunks.as_slice(),
            [SctpChunk::Sack(s)] if s.cum_tsn_ack == next_tsn
        ));
        next_tsn = next_tsn.wrapping_add(1);

        // 2. Oversize multi-fragment message (B=1,E=0 then B=0,E=1) on stream 2 must absorb tail cleanly.
        let bad_b = make_pkt(next_tsn, 2, 3, true, false, PPID_WEBRTC_BINARY, &[0xBB; 20]);
        assert!(matches!(
            server.handle_packet(t0, &bad_b),
            Err(WebRtcProtoError::Sctp(SctpError::MessageTooLarge))
        ));
        assert_eq!(server.peer_cum_tsn, Some(next_tsn));
        let _ = server.pop_outgoing().expect("SACK after bad B=1");
        next_tsn = next_tsn.wrapping_add(1);
        let bad_e = make_pkt(next_tsn, 2, 3, false, true, PPID_WEBRTC_BINARY, &[0xCC; 4]);
        server.handle_packet(t0, &bad_e).unwrap();
        assert_eq!(server.peer_cum_tsn, Some(next_tsn));
        let _ = server.pop_outgoing().expect("SACK after skipped tail");
        next_tsn = next_tsn.wrapping_add(1);

        // 3. Invalid UTF-8 on stream 2 arrives AFTER a queued valid stream 0 packet in ooo_chunks:
        //    both must advance and stream 0's message must be delivered via drain_ooo.
        let good_tsn = next_tsn.wrapping_add(1);
        let good_ooo = make_pkt(good_tsn, 0, 2, true, true, PPID_WEBRTC_STRING, b"ok");
        server.handle_packet(t0, &good_ooo).unwrap();
        let _ = server.pop_outgoing();

        let bad_utf8 = make_pkt(
            next_tsn,
            2,
            4,
            true,
            true,
            PPID_WEBRTC_STRING,
            &[0xFF, 0xFE],
        );
        assert!(matches!(
            server.handle_packet(t0, &bad_utf8),
            Err(WebRtcProtoError::Sctp(SctpError::InvalidUtf8))
        ));
        assert_eq!(server.peer_cum_tsn, Some(good_tsn));
        assert!(server.ooo_chunks.is_empty());
        let final_sack =
            SctpPacket::decode_exact(server.pop_outgoing().expect("final SACK")).unwrap();
        assert!(matches!(
            final_sack.chunks.as_slice(),
            [SctpChunk::Sack(s)] if s.cum_tsn_ack == good_tsn
        ));
        let mut delivered = Vec::new();
        while let Some(ev) = server.pop_event() {
            if let DataChannelEvent::Message(msg) = ev {
                delivered.push(msg);
            }
        }
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].stream_id, 0);
        assert_eq!(delivered[0].payload, DataChannelPayload::Text("ok".into()));
    }
}
