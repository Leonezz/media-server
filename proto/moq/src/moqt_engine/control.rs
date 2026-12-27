//! Each endpoint sends a SETUP on its own long-lived unidirectional stream.
//! The local stream can be blocked on credit while the peer is already sending.
use moq_formats::transport::{
    data_streams::STREAM_TYPE_PADDING,
    messages::{ControlStreamMessage, MSG_SETUP, SetupMessage},
};
use moq_quinn_proto::{Dir, StreamId};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteReader, WireDecode, WireEncode, WireFrame};

use super::{
    AuthToken, Duration, HashMap, Instant, MAX_UNRESOLVED_ALIAS_STREAM_BYTES,
    MAX_UNRESOLVED_ALIAS_STREAMS, MAX_UNRESOLVED_ALIAS_TOTAL_BYTES, MoqEndpointRole, MoqProtoError,
    MoqUnderlayKind, MoqtControlTrace, MoqtSessionEngine, MoqtSessionEvent, MoqtTransportAction,
    ObjectMode, OutboundUniContext, RequestId, SessionErrorCode, SetupOption,
};
use crate::errors::MoqProtoResult;

#[derive(Debug)]
enum SetupPhase {
    Exchanging { deadline: Instant },
    Established,
    Draining,
    Closed,
}

// Bound replay work independently of byte limits on a peer trickling data.
pub(super) const MAX_PRE_SETUP_READS_PER_STREAM: usize = 1024;

#[derive(Debug)]
struct TimedRead {
    end: usize,
    at: Instant,
}

/// During setup the same buffer handles split type prefixes and reordered
/// request or data streams. A reset discards only its own stream.
#[derive(Debug)]
struct DeferredStream {
    first_request_end: RequestId,
    data: BytesMut,
    fin: bool,
    // Only a known data stream in opaque mode needs its original read times.
    reads: Vec<TimedRead>,
}

impl DeferredStream {
    fn retained_bytes(&self) -> usize {
        self.data.len() + self.reads.capacity() * std::mem::size_of::<TimedRead>()
    }

    fn record_read(&mut self, at: Instant, end: usize) -> bool {
        if let Some(read) = self.reads.last_mut()
            && read.at == at
        {
            read.end = end;
        } else if self.reads.len() >= MAX_PRE_SETUP_READS_PER_STREAM {
            return false;
        } else {
            self.reads.push(TimedRead { end, at });
        }
        true
    }
}

#[derive(Debug)]
pub(super) struct SessionControl {
    kind: MoqUnderlayKind,
    phase: SetupPhase,
    local: Option<StreamId>,
    remote: Option<StreamId>,
    receive: BytesMut,
    local_trace: Option<Bytes>,
    peer_updates: Option<u64>,
    pub(super) peer_filter_ranges: u64,
    pending: HashMap<StreamId, DeferredStream>,
    pending_bytes: usize,
}

impl SessionControl {
    pub(super) fn new(
        kind: MoqUnderlayKind,
        now: Instant,
        timeout: Duration,
    ) -> MoqProtoResult<Self> {
        let deadline = now
            .checked_add(timeout)
            .ok_or(MoqProtoError::TimeoutOverflow("setup"))?;
        Ok(Self {
            kind,
            phase: SetupPhase::Exchanging { deadline },
            local: None,
            remote: None,
            receive: BytesMut::new(),
            local_trace: None,
            peer_updates: None,
            peer_filter_ranges: 0,
            pending: HashMap::new(),
            pending_bytes: 0,
        })
    }

    pub(super) const fn deadline(&self) -> Option<Instant> {
        match self.phase {
            SetupPhase::Exchanging { deadline } => Some(deadline),
            _ => None,
        }
    }

    pub(super) const fn established(&self) -> bool {
        matches!(self.phase, SetupPhase::Established | SetupPhase::Draining)
    }

    pub(super) fn accepting(&self) -> bool {
        matches!(self.phase, SetupPhase::Established)
    }

    pub(super) fn update_limit(&self) -> usize {
        match self.peer_updates {
            Some(0) => super::MAX_PENDING_STREAMS,
            Some(n) => n.min(super::MAX_PENDING_STREAMS as u64) as usize,
            None => 0,
        }
    }

    pub(super) fn is_control(&self, id: StreamId) -> bool {
        self.local == Some(id) || self.remote == Some(id)
    }

    pub(super) fn close(&mut self) {
        self.phase = SetupPhase::Closed;
        self.pending.clear();
        self.pending_bytes = 0;
        self.receive.clear();
        self.local_trace = None;
    }

    pub(super) fn discard_deferred(&mut self, id: StreamId) {
        self.take(id);
    }

    fn take(&mut self, id: StreamId) -> Option<DeferredStream> {
        let stream = self.pending.remove(&id)?;
        self.pending_bytes -= stream.retained_bytes();
        Some(stream)
    }
}

impl MoqtSessionEngine {
    pub(super) fn open_control(
        &mut self,
        path: Option<String>,
        authority: Option<String>,
        token: Option<AuthToken>,
    ) -> MoqProtoResult<()> {
        let mut options = Vec::with_capacity(5);
        if self.role == MoqEndpointRole::Client {
            if self.control.kind == MoqUnderlayKind::RawQuic {
                options.push(SetupOption::Path(
                    path.ok_or(MoqProtoError::Protocol("missing native PATH"))?,
                ));
                options.push(SetupOption::Authority(
                    authority.ok_or(MoqProtoError::Protocol("missing native AUTHORITY"))?,
                ));
            }
            if let Some(token) = token {
                if matches!(token, AuthToken::Delete { .. } | AuthToken::UseAlias { .. }) {
                    return Err(MoqProtoError::Protocol("invalid SETUP token operation"));
                }
                options.push(SetupOption::AuthorizationToken(token));
            }
        }
        if self.cfg.max_auth_token_cache_size != 0 {
            options.push(SetupOption::MaxAuthTokenCacheSize(
                self.cfg.max_auth_token_cache_size,
            ));
        }
        if !self.cfg.server_implementation.is_empty() {
            options.push(SetupOption::MoqtImplementation(
                self.cfg.server_implementation.clone().into(),
            ));
        }
        let initial_bytes =
            ControlStreamMessage::Setup(SetupMessage { options }).encode_to_bytes()?;
        if self.record_wire_traces {
            self.control.local_trace = Some(initial_bytes.clone());
        }
        self.pending_actions
            .push(MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Control,
                initial_bytes,
                fin: false,
            });
        Ok(())
    }

    pub(super) fn register_opened_control_stream(&mut self, id: StreamId) {
        if self.closed {
            return;
        }
        if self.control.local.replace(id).is_some() {
            self.fail_session(
                SessionErrorCode::InternalError,
                "duplicate local control stream",
            );
            return;
        }
        if let Some(bytes) = self.control.local_trace.take() {
            self.record_tx_trace(id, "SETUP", &bytes);
        }
        self.activate_session();
        if let Some(remote) = self.control.remote
            && self.control.established()
            && !self.control.receive.is_empty()
        {
            self.receive_control(remote, &[], false);
        }
    }

    fn activate_session(&mut self) {
        if !matches!(self.control.phase, SetupPhase::Exchanging { .. })
            || self.control.local.is_none()
            || self.control.peer_updates.is_none()
        {
            return;
        }
        self.control.phase = SetupPhase::Established;
        self.pending_events.push(MoqtSessionEvent::SetupCompleted {
            version: self.version,
        });
        let pending = std::mem::take(&mut self.control.pending);
        self.control.pending_bytes = 0;
        for (id, stream) in pending {
            if self.closed {
                break;
            }
            match id.dir() {
                Dir::Bi => self.handle_bi_stream_data(id, &stream.data, stream.fin),
                Dir::Uni if !stream.reads.is_empty() => {
                    // Replay original boundaries without rolling back the engine clock.
                    // An empty FIN can arrive later than the final payload byte.
                    let mut start = 0;
                    let count = stream.reads.len();
                    for (index, read) in stream.reads.into_iter().enumerate() {
                        if self.closed {
                            break;
                        }
                        self.handle_object_stream(
                            id,
                            &stream.data[start..read.end],
                            stream.fin && index + 1 == count,
                            stream.first_request_end,
                            read.at,
                        );
                        start = read.end;
                    }
                }
                Dir::Uni => self.route_uni(id, &stream.data, stream.fin, stream.first_request_end),
            }
        }
    }

    pub(super) fn defer_stream(&mut self, id: StreamId, data: &[u8], fin: bool) {
        let first_request_end = self.local.next;
        self.defer_at(id, data, fin, first_request_end, None);
    }

    fn defer_object(&mut self, id: StreamId, data: &[u8], fin: bool, end: RequestId) {
        let at = (self.cfg.object_mode == ObjectMode::Opaque).then_some(self.now);
        self.defer_at(id, data, fin, end, at);
    }

    fn defer_at(
        &mut self,
        id: StreamId,
        data: &[u8],
        fin: bool,
        first_request_end: RequestId,
        received_at: Option<Instant>,
    ) {
        let control = &mut self.control;
        if control.pending.len() >= MAX_UNRESOLVED_ALIAS_STREAMS
            && !control.pending.contains_key(&id)
        {
            return self.pre_setup_full();
        }
        let stream = control.pending.entry(id).or_insert_with(|| DeferredStream {
            first_request_end,
            data: BytesMut::new(),
            fin: false,
            reads: Vec::new(),
        });
        let before = stream.retained_bytes();
        if let Some(at) = received_at
            && (!data.is_empty() || fin)
            && !stream.record_read(at, stream.data.len() + data.len())
        {
            return self.pre_setup_full();
        }
        let retained = stream.retained_bytes() + data.len();
        let added = retained - before;
        if retained > MAX_UNRESOLVED_ALIAS_STREAM_BYTES
            || added > MAX_UNRESOLVED_ALIAS_TOTAL_BYTES - control.pending_bytes
        {
            return self.pre_setup_full();
        }
        stream.data.extend_from_slice(data);
        stream.fin |= fin;
        control.pending_bytes += added;
    }

    fn pre_setup_full(&mut self) {
        self.fail_session(
            SessionErrorCode::InternalError,
            "pre-SETUP stream budget exhausted",
        );
    }

    /// The first vi64 on each uni stream is its type. SETUP is itself the
    /// first message on the control stream, with no additional preface.
    pub fn handle_uni_stream_data(&mut self, id: StreamId, data: &[u8], fin: bool) {
        if self.closed {
            return;
        }
        if self.control.remote == Some(id) {
            self.receive_control(id, data, fin);
            return;
        }
        if self.inbound_uni.contains_key(&id) || self.ignored_inbound_uni.contains(&id) {
            self.handle_object_stream(id, data, fin, self.local.next, self.now);
            return;
        }
        // A complete deferred type can only be an object stream. Keep its
        // original read boundaries, even for short fragments.
        if !self.control.established()
            && let Some(pending) = self.control.pending.get(&id)
            && ByteReader::from_slice(&pending.data)
                .try_read_vi64()
                .is_some()
        {
            self.defer_object(id, data, fin, pending.first_request_end);
            return;
        }
        if let Some(mut pending) = self.control.take(id) {
            pending.data.extend_from_slice(data);
            self.route_uni(
                id,
                &pending.data,
                pending.fin || fin,
                pending.first_request_end,
            );
        } else {
            self.route_uni(id, data, fin, self.local.next);
        }
    }

    fn route_uni(&mut self, id: StreamId, data: &[u8], fin: bool, end: RequestId) {
        match ByteReader::from_slice(data).try_read_vi64() {
            None if fin => self.fail_session(
                SessionErrorCode::InvalidStreamHeader,
                "truncated stream type",
            ),
            None => self.defer_at(id, data, false, end, None),
            Some(MSG_SETUP) if self.control.remote.is_some() => {
                self.fail_session(
                    SessionErrorCode::UnexpectedMessage,
                    "duplicate control stream",
                );
            }
            Some(MSG_SETUP) => {
                self.control.remote = Some(id);
                self.receive_control(id, data, fin);
            }
            Some(STREAM_TYPE_PADDING) => {
                if !fin {
                    self.evict_inbound_uni_stream(id, false);
                }
            }
            Some(_) if !self.control.established() => self.defer_object(id, data, fin, end),
            Some(_) => self.handle_object_stream(id, data, fin, end, self.now),
        }
    }

    fn receive_control(&mut self, id: StreamId, data: &[u8], fin: bool) {
        if fin {
            self.fail_session(SessionErrorCode::ClosedControlStream, "control FIN");
            return;
        }
        if self.control.peer_updates.is_some()
            && self.control.local.is_none()
            && data.len()
                > MAX_UNRESOLVED_ALIAS_STREAM_BYTES.saturating_sub(self.control.receive.len())
        {
            self.fail_session(
                SessionErrorCode::InternalError,
                "pre-SETUP control budget exhausted",
            );
            return;
        }
        self.control.receive.extend_from_slice(data);
        while !self.closed {
            // No request or follow-up may escape before both SETUPs.
            if self.control.peer_updates.is_some() && self.control.local.is_none() {
                return;
            }
            let bytes = &mut self.control.receive;
            let length = match ControlStreamMessage::peek_frame_len(bytes) {
                Ok(Some(n)) if n <= bytes.len() => n,
                Ok(_) => return,
                Err(e) => return self.fail_decode(e, "moq.control.header"),
            };
            let raw = bytes.split_to(length).freeze();
            let msg = match ControlStreamMessage::decode_exact(raw.clone()) {
                Ok(msg) => msg,
                Err(e) => return self.fail_decode(e, "moq.control"),
            };
            if self.record_wire_traces {
                self.wire_traces.push(MoqtControlTrace {
                    is_tx: false,
                    stream_id: u64::from(id),
                    msg_kind: msg.message_name(),
                    raw_bytes: raw,
                });
            }
            match msg {
                ControlStreamMessage::Setup(setup) => {
                    if self.control.peer_updates.is_some() {
                        self.fail_session(SessionErrorCode::UnexpectedMessage, "duplicate SETUP");
                        return;
                    }
                    let raw_client = self.control.kind == MoqUnderlayKind::RawQuic
                        && self.role == MoqEndpointRole::Server;
                    if setup.path().is_some() != raw_client {
                        self.fail_session(
                            SessionErrorCode::InvalidPath,
                            "invalid SETUP path for transport",
                        );
                        return;
                    }
                    if setup.authority().is_some() != raw_client {
                        self.fail_session(
                            SessionErrorCode::InvalidAuthority,
                            "invalid SETUP authority for transport",
                        );
                        return;
                    }
                    if let Err(code) = self
                        .tokens
                        .setup(&setup.options, self.cfg.max_auth_token_cache_size)
                    {
                        self.fail_session(code, "invalid SETUP authorization token");
                        return;
                    }
                    self.control.peer_updates = Some(setup.max_request_updates());
                    self.control.peer_filter_ranges = setup.max_filter_ranges();
                    self.activate_session();
                }
                ControlStreamMessage::Goaway(goaway) => {
                    if !self.control.accepting() {
                        self.fail_session(SessionErrorCode::UnexpectedMessage, "unexpected GOAWAY");
                        return;
                    }
                    if self.role == MoqEndpointRole::Server && !goaway.new_session_uri.is_empty() {
                        self.fail_session(
                            SessionErrorCode::RoleViolation,
                            "client GOAWAY with URI",
                        );
                        return;
                    }
                    self.control.phase = SetupPhase::Draining;
                    self.pending_events.push(MoqtSessionEvent::GoawayReceived {
                        new_session_uri: goaway.new_session_uri,
                        timeout: goaway.timeout,
                    });
                }
            }
        }
    }
}
