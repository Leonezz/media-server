use std::collections::{HashMap, HashSet};

use moq_formats::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{ALPN_H3, ALPN_MOQT, ALPN_MOQT_DRAFT23, MoqtVersion},
    webtransport::{
        H3_FRAME_WEBTRANSPORT_BI_STREAM, H3Frame, H3UniStreamType, WebTransportConnectRequest,
        WebTransportConnectResponse, decode_wt_datagram, encode_wt_datagram, write_wt_bi_header,
        write_wt_uni_header,
    },
};
use quinn_proto::{Dir, StreamId};
use serde::{Deserialize, Serialize};
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use utils::net::BrowserOrigins;
use wire_codec::{ByteReader, ByteWriter};

/// Endpoint role in a Media over QUIC connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoqEndpointRole {
    Server,
    Client,
}

/// Strongly-typed underlying transport mode negotiated via TLS ALPN.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoqUnderlayKind {
    RawQuic,
    #[serde(rename = "webtransport")]
    WebTransport,
}

impl MoqUnderlayKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RawQuic => "raw_quic",
            Self::WebTransport => "webtransport",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnderlayAction {
    /// Open a local HTTP/3 Control unidirectional stream (`0x00` + `SETTINGS`).
    OpenH3ControlUni { initial_bytes: Bytes },
    /// Open the client HTTP/3 Extended `CONNECT :protocol=webtransport` bidirectional stream.
    OpenClientWtConnectBi { initial_bytes: Bytes },
    /// Write framing bytes directly onto an existing QUIC stream.
    WriteRawQuicStream {
        stream_id: StreamId,
        bytes: Bytes,
        fin: bool,
    },
    /// Close the entire QUIC connection with an application/H3 error code.
    CloseConnection { code: u64, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnderlayEvent {
    /// Underlay framing is established and ready for MOQT control/request/data streams.
    SessionReady {
        kind: MoqUnderlayKind,
        version: MoqtVersion,
    },
    AppBiStreamData {
        stream_id: StreamId,
        data: Bytes,
        fin: bool,
    },
    AppUniStreamData {
        stream_id: StreamId,
        data: Bytes,
        fin: bool,
    },
    AppDatagram {
        data: Bytes,
    },
    SessionClosed {
        reason: String,
    },
}

#[derive(Debug, Default)]
pub struct UnderlayPoll {
    pub actions: Vec<UnderlayAction>,
    pub events: Vec<UnderlayEvent>,
}

const MAX_PRE_CONNECT_STREAMS: usize = 16;
const MAX_PRE_CONNECT_BYTES: usize = 64 * 1024;
const MAX_IGNORED_UNI_STREAMS: usize = 1024;

/// Deterministic Sans-I/O underlay adapter unifying Raw QUIC (`moqt` / `moqt-23` ALPN)
/// and WebTransport over HTTP/3 (`h3` ALPN) symmetrically for both servers and clients.
#[derive(Debug)]
pub struct UnderlayFramingEngine {
    role: MoqEndpointRole,
    kind: MoqUnderlayKind,
    expected_wt_path_prefix: String,
    browser_origins: BrowserOrigins,
    client_authority: String,
    client_path: String,
    negotiated_version: MoqtVersion,
    wt_session_id: Option<u64>,
    wt_connect_stream: Option<StreamId>,
    wt_connect_established: bool,
    wt_connect_rx_buf: BytesMut,
    peer_h3_control_stream: Option<StreamId>,
    peer_control_buf: BytesMut,
    ignored_uni_streams: HashSet<StreamId>,
    active_app_bi: HashSet<StreamId>,
    active_app_uni: HashSet<StreamId>,
    pending_bi: HashMap<StreamId, (BytesMut, bool)>,
    pending_uni: HashMap<StreamId, (BytesMut, bool)>,
}

impl UnderlayFramingEngine {
    pub(crate) fn with_browser_origins(mut self, origins: BrowserOrigins) -> Self {
        self.browser_origins = origins;
        self
    }

    /// Construct a server-role underlay engine from the negotiated TLS ALPN.
    pub fn from_alpn(
        alpn: &[u8],
        expected_wt_path_prefix: impl Into<String>,
    ) -> MoqFormatResult<Self> {
        let (kind, version) = parse_alpn_kind_and_version(alpn)?;
        Ok(Self {
            role: MoqEndpointRole::Server,
            kind,
            expected_wt_path_prefix: expected_wt_path_prefix.into(),
            browser_origins: BrowserOrigins::Any,
            client_authority: String::new(),
            client_path: String::new(),
            negotiated_version: version,
            wt_session_id: None,
            wt_connect_stream: None,
            wt_connect_established: false,
            wt_connect_rx_buf: BytesMut::new(),
            peer_h3_control_stream: None,
            peer_control_buf: BytesMut::new(),
            ignored_uni_streams: HashSet::new(),
            active_app_bi: HashSet::new(),
            active_app_uni: HashSet::new(),
            pending_bi: HashMap::new(),
            pending_uni: HashMap::new(),
        })
    }

    /// Construct a client-role underlay engine from the negotiated TLS ALPN, `:authority`, and `:path`.
    pub fn new_client_from_alpn(
        alpn: &[u8],
        authority: impl Into<String>,
        path: impl Into<String>,
    ) -> MoqFormatResult<Self> {
        let (kind, version) = parse_alpn_kind_and_version(alpn)?;
        let path_str = path.into();
        let normalized_path = if path_str.is_empty() {
            "/".to_owned()
        } else {
            path_str
        };
        Ok(Self {
            role: MoqEndpointRole::Client,
            kind,
            expected_wt_path_prefix: String::new(),
            browser_origins: BrowserOrigins::Any,
            client_authority: authority.into(),
            client_path: normalized_path,
            negotiated_version: version,
            wt_session_id: None,
            wt_connect_stream: None,
            wt_connect_established: false,
            wt_connect_rx_buf: BytesMut::new(),
            peer_h3_control_stream: None,
            peer_control_buf: BytesMut::new(),
            ignored_uni_streams: HashSet::new(),
            active_app_bi: HashSet::new(),
            active_app_uni: HashSet::new(),
            pending_bi: HashMap::new(),
            pending_uni: HashMap::new(),
        })
    }

    pub const fn role(&self) -> MoqEndpointRole {
        self.role
    }

    pub const fn kind(&self) -> MoqUnderlayKind {
        self.kind
    }

    pub const fn negotiated_version(&self) -> MoqtVersion {
        self.negotiated_version
    }

    /// Bind the QUIC `StreamId` allocated for [`UnderlayAction::OpenClientWtConnectBi`].
    pub fn register_client_wt_connect_stream(&mut self, stream_id: StreamId) {
        self.wt_connect_stream = Some(stream_id);
        self.wt_session_id = Some(u64::from(stream_id));
    }

    /// Register a locally initiated application bidirectional stream so peer response bytes on the
    /// reverse half (which carry no `0x41` WebTransport prefix per `draft-ietf-webtrans-http3` §4.2)
    /// are routed directly as [`UnderlayEvent::AppBiStreamData`].
    pub fn register_local_app_bi_stream(&mut self, stream_id: StreamId) {
        if self.kind == MoqUnderlayKind::WebTransport {
            self.active_app_bi.insert(stream_id);
        }
    }

    /// Invoked once when the QUIC TLS handshake completes.
    pub fn on_connection_established(&mut self) -> UnderlayPoll {
        let mut poll = UnderlayPoll::default();
        match (self.role, self.kind) {
            (_, MoqUnderlayKind::RawQuic) => {
                poll.events.push(UnderlayEvent::SessionReady {
                    kind: MoqUnderlayKind::RawQuic,
                    version: self.negotiated_version,
                });
            }
            (MoqEndpointRole::Server, MoqUnderlayKind::WebTransport) => {
                poll.actions.push(UnderlayAction::OpenH3ControlUni {
                    initial_bytes: H3Frame::encode_control_stream_init(),
                });
            }
            (MoqEndpointRole::Client, MoqUnderlayKind::WebTransport) => {
                poll.actions.push(UnderlayAction::OpenH3ControlUni {
                    initial_bytes: H3Frame::encode_control_stream_init(),
                });
                let req = WebTransportConnectRequest {
                    authority: self.client_authority.clone(),
                    path: self.client_path.clone(),
                    available_protocols: vec!["moqt".to_owned(), "moqt-23".to_owned()],
                };
                match req.encode_request() {
                    Ok(initial_bytes) => {
                        poll.actions
                            .push(UnderlayAction::OpenClientWtConnectBi { initial_bytes });
                    }
                    Err(e) => {
                        poll.actions.push(UnderlayAction::CloseConnection {
                            code: 0x0101,
                            reason: e.to_string(),
                        });
                    }
                }
            }
        }
        poll
    }

    /// Prefix bytes that must be written at the start of a locally opened application stream.
    pub fn encode_local_stream_open_prefix(&self, dir: Dir) -> MoqFormatResult<Option<Bytes>> {
        match self.kind {
            MoqUnderlayKind::RawQuic => Ok(None),
            MoqUnderlayKind::WebTransport => {
                let sid = self
                    .wt_session_id
                    .filter(|_| self.wt_connect_established)
                    .ok_or_else(|| {
                        MoqFormatError::WebTransportFraming(
                            "cannot open WebTransport stream before CONNECT completes".to_owned(),
                        )
                    })?;
                let mut buf = BytesMut::with_capacity(8);
                let mut writer = ByteWriter::new(&mut buf);
                match dir {
                    Dir::Bi => write_wt_bi_header(sid, &mut writer)?,
                    Dir::Uni => write_wt_uni_header(sid, &mut writer)?,
                }
                Ok(Some(buf.freeze()))
            }
        }
    }

    pub fn wrap_outgoing_datagram(&self, payload: Bytes) -> MoqFormatResult<Bytes> {
        match self.kind {
            MoqUnderlayKind::RawQuic => Ok(payload),
            MoqUnderlayKind::WebTransport => {
                let sid = self
                    .wt_session_id
                    .filter(|_| self.wt_connect_established)
                    .ok_or_else(|| {
                        MoqFormatError::WebTransportFraming(
                            "cannot send WebTransport datagram before CONNECT completes".to_owned(),
                        )
                    })?;
                encode_wt_datagram(sid, &payload)
            }
        }
    }

    pub fn handle_datagram(&mut self, dgram: Bytes) -> UnderlayPoll {
        let mut poll = UnderlayPoll::default();
        match self.kind {
            MoqUnderlayKind::RawQuic => {
                poll.events.push(UnderlayEvent::AppDatagram { data: dgram });
            }
            MoqUnderlayKind::WebTransport => match decode_wt_datagram(dgram) {
                Ok((sid, body))
                    if self.wt_connect_established && Some(sid) == self.wt_session_id =>
                {
                    poll.events.push(UnderlayEvent::AppDatagram { data: body });
                }
                Ok(_) => {}
                Err(e) => {
                    poll.actions.push(UnderlayAction::CloseConnection {
                        code: 0x0108, // H3_FRAME_ERROR
                        reason: e.to_string(),
                    });
                }
            },
        }
        poll
    }

    /// Retire framing state on RESET or local STOP without reporting a successful FIN.
    /// A reset on an HTTP/3 control or WebTransport CONNECT stream is fatal.
    pub(crate) fn release_stream(&mut self, id: StreamId) -> bool {
        self.ignored_uni_streams.remove(&id);
        self.active_app_bi.remove(&id);
        self.active_app_uni.remove(&id);
        self.pending_bi.remove(&id);
        self.pending_uni.remove(&id);
        self.peer_h3_control_stream == Some(id) || self.wt_connect_stream == Some(id)
    }

    /// Feed incoming stream chunk `(stream_id, data, fin)` from `quinn_proto::Connection`.
    pub fn handle_stream_data(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
    ) -> UnderlayPoll {
        let mut poll = UnderlayPoll::default();

        if self.kind == MoqUnderlayKind::RawQuic {
            let bytes = Bytes::copy_from_slice(data);
            match stream_id.dir() {
                Dir::Bi => poll.events.push(UnderlayEvent::AppBiStreamData {
                    stream_id,
                    data: bytes,
                    fin,
                }),
                Dir::Uni => poll.events.push(UnderlayEvent::AppUniStreamData {
                    stream_id,
                    data: bytes,
                    fin,
                }),
            }
            return poll;
        }

        // WebTransport over HTTP/3 demultiplexing
        match stream_id.dir() {
            Dir::Uni => self.handle_wt_uni_stream(stream_id, data, fin, &mut poll),
            Dir::Bi => self.handle_wt_bi_stream(stream_id, data, fin, &mut poll),
        }

        poll
    }

    fn handle_wt_uni_stream(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) {
        if self.ignored_uni_streams.contains(&stream_id) {
            if fin {
                self.ignored_uni_streams.remove(&stream_id);
            }
            return;
        }
        if self.active_app_uni.contains(&stream_id) {
            if fin {
                self.active_app_uni.remove(&stream_id);
            }
            poll.events.push(UnderlayEvent::AppUniStreamData {
                stream_id,
                data: Bytes::copy_from_slice(data),
                fin,
            });
            return;
        }
        if Some(stream_id) == self.peer_h3_control_stream {
            if self.peer_control_buf.len().saturating_add(data.len()) > MAX_PRE_CONNECT_BYTES {
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0107,
                    reason: "HTTP/3 control stream buffer limit exceeded".to_owned(),
                });
                return;
            }
            self.peer_control_buf.extend_from_slice(data);
            if let Err(e) = self.drain_peer_h3_control() {
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0109, // H3_SETTINGS_ERROR / FRAME_ERROR
                    reason: e.to_string(),
                });
            }
            return;
        }

        if !self.pending_uni.contains_key(&stream_id)
            && self.pending_stream_count() >= MAX_PRE_CONNECT_STREAMS
        {
            poll.actions.push(UnderlayAction::CloseConnection {
                code: 0x0105,
                reason: "too many buffered pre-CONNECT WebTransport streams".to_owned(),
            });
            return;
        }
        if self.pending_buffered_bytes().saturating_add(data.len()) > MAX_PRE_CONNECT_BYTES {
            self.pending_uni.remove(&stream_id);
            poll.actions.push(UnderlayAction::CloseConnection {
                code: 0x0107,
                reason: "pre-CONNECT WebTransport stream buffer limit exceeded".to_owned(),
            });
            return;
        }

        let (buf, pending_fin) = self.pending_uni.entry(stream_id).or_default();
        buf.extend_from_slice(data);
        *pending_fin |= fin;
        let fin = *pending_fin;

        let mut peek = ByteReader::from_slice(&buf[..]);
        let start_len = peek.remaining();
        let Some(stype) = peek.try_read_quic_varint() else {
            if fin {
                self.pending_uni.remove(&stream_id);
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0108,
                    reason: "truncated HTTP/3 unidirectional stream header".to_owned(),
                });
            }
            return;
        };

        match H3UniStreamType::from_wire(stype) {
            H3UniStreamType::Control => {
                let consumed = start_len - peek.remaining();
                let (mut rest, _fin) = self.pending_uni.remove(&stream_id).unwrap();
                rest.advance(consumed);
                if self.peer_h3_control_stream.is_some() {
                    poll.actions.push(UnderlayAction::CloseConnection {
                        code: 0x0105, // H3_STREAM_CREATION_ERROR
                        reason: "duplicate HTTP/3 control stream".to_owned(),
                    });
                    return;
                }
                self.peer_h3_control_stream = Some(stream_id);
                self.peer_control_buf.extend_from_slice(&rest);
                if let Err(e) = self.drain_peer_h3_control() {
                    poll.actions.push(UnderlayAction::CloseConnection {
                        code: 0x0109,
                        reason: e.to_string(),
                    });
                }
            }
            H3UniStreamType::QpackEncoder
            | H3UniStreamType::QpackDecoder
            | H3UniStreamType::Unknown(_) => {
                self.pending_uni.remove(&stream_id);
                if !fin {
                    if self.ignored_uni_streams.len() >= MAX_IGNORED_UNI_STREAMS {
                        poll.actions.push(UnderlayAction::CloseConnection {
                            code: 0x0105,
                            reason: "too many ignored HTTP/3 unidirectional streams".to_owned(),
                        });
                        return;
                    }
                    self.ignored_uni_streams.insert(stream_id);
                }
            }
            H3UniStreamType::Push => {
                self.pending_uni.remove(&stream_id);
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0105,
                    reason: "unexpected HTTP/3 push stream".to_owned(),
                });
            }
            H3UniStreamType::WebTransport => {
                let Some(sid) = peek.try_read_quic_varint() else {
                    if fin {
                        self.pending_uni.remove(&stream_id);
                        poll.actions.push(UnderlayAction::CloseConnection {
                            code: 0x0108,
                            reason: "truncated WebTransport unidirectional stream header"
                                .to_owned(),
                        });
                    }
                    return; // Wait for full session_id varint
                };
                // Keep buffered if Extended CONNECT hasn't completed yet (out-of-order QUIC packets)
                if !self.wt_connect_established {
                    return;
                }
                let Some(expected_sid) = self.wt_session_id else {
                    return;
                };
                let consumed = start_len - peek.remaining();
                let (mut rest, fin) = self.pending_uni.remove(&stream_id).unwrap();
                rest.advance(consumed);
                if sid != expected_sid {
                    if !fin {
                        if self.ignored_uni_streams.len() >= MAX_IGNORED_UNI_STREAMS {
                            poll.actions.push(UnderlayAction::CloseConnection {
                                code: 0x0105,
                                reason: "too many ignored WebTransport unidirectional streams"
                                    .to_owned(),
                            });
                            return;
                        }
                        self.ignored_uni_streams.insert(stream_id);
                    }
                    return;
                }
                if !fin {
                    self.active_app_uni.insert(stream_id);
                }
                if !rest.is_empty() || fin {
                    poll.events.push(UnderlayEvent::AppUniStreamData {
                        stream_id,
                        data: rest.freeze(),
                        fin,
                    });
                }
            }
        }
    }

    fn handle_wt_bi_stream(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) {
        if Some(stream_id) == self.wt_connect_stream {
            if self.role == MoqEndpointRole::Client && !self.wt_connect_established {
                self.handle_client_wt_connect_response(data, fin, poll);
                return;
            }
            if fin {
                poll.events.push(UnderlayEvent::SessionClosed {
                    reason: "WebTransport CONNECT stream closed by peer".to_owned(),
                });
            }
            return;
        }
        if self.active_app_bi.contains(&stream_id) {
            if fin {
                self.active_app_bi.remove(&stream_id);
            }
            poll.events.push(UnderlayEvent::AppBiStreamData {
                stream_id,
                data: Bytes::copy_from_slice(data),
                fin,
            });
            return;
        }

        if !self.pending_bi.contains_key(&stream_id)
            && self.pending_stream_count() >= MAX_PRE_CONNECT_STREAMS
        {
            poll.actions.push(UnderlayAction::CloseConnection {
                code: 0x0105,
                reason: "too many buffered pre-CONNECT WebTransport streams".to_owned(),
            });
            return;
        }
        if self.pending_buffered_bytes().saturating_add(data.len()) > MAX_PRE_CONNECT_BYTES {
            self.pending_bi.remove(&stream_id);
            poll.actions.push(UnderlayAction::CloseConnection {
                code: 0x0107,
                reason: "pre-CONNECT WebTransport stream buffer limit exceeded".to_owned(),
            });
            return;
        }

        let (buf, pending_fin) = self.pending_bi.entry(stream_id).or_default();
        buf.extend_from_slice(data);
        *pending_fin |= fin;
        let fin = *pending_fin;

        let mut peek = ByteReader::from_slice(&buf[..]);
        let start_len = peek.remaining();
        let Some(first) = peek.try_read_quic_varint() else {
            if fin {
                self.pending_bi.remove(&stream_id);
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0108,
                    reason: "truncated HTTP/3 bidirectional stream header".to_owned(),
                });
            }
            return;
        };

        if first == H3_FRAME_WEBTRANSPORT_BI_STREAM {
            let Some(sid) = peek.try_read_quic_varint() else {
                if fin {
                    self.pending_bi.remove(&stream_id);
                    poll.actions.push(UnderlayAction::CloseConnection {
                        code: 0x0108,
                        reason: "truncated WebTransport bidirectional stream header".to_owned(),
                    });
                }
                return;
            };
            if !self.wt_connect_established {
                return;
            }
            let Some(expected_sid) = self.wt_session_id else {
                return;
            };
            let consumed = start_len - peek.remaining();
            let (mut rest, fin) = self.pending_bi.remove(&stream_id).unwrap();
            rest.advance(consumed);
            if sid != expected_sid {
                return;
            }
            if !fin {
                self.active_app_bi.insert(stream_id);
            }
            if !rest.is_empty() || fin {
                poll.events.push(UnderlayEvent::AppBiStreamData {
                    stream_id,
                    data: rest.freeze(),
                    fin,
                });
            }
            return;
        }

        if self.role == MoqEndpointRole::Client {
            // Unexpected non-WT bidirectional stream initiated by server
            self.pending_bi.remove(&stream_id);
            poll.actions.push(UnderlayAction::CloseConnection {
                code: 0x0105,
                reason: "server opened unexpected non-WebTransport bidirectional stream".to_owned(),
            });
            return;
        }

        // Server role: this must be the HTTP/3 Extended CONNECT request stream
        match H3Frame::try_decode(buf) {
            Ok(Some(H3Frame::Headers(hdrs))) => {
                self.pending_bi.remove(&stream_id);
                let origins = hdrs
                    .iter()
                    .filter(|h| h.name.eq_ignore_ascii_case("origin"))
                    .map(|h| h.value.as_bytes());
                if !self.browser_origins.allows_request(origins) {
                    poll.actions.push(UnderlayAction::CloseConnection {
                        code: 0x010B,
                        reason: "WebTransport origin denied".to_owned(),
                    });
                    return;
                }
                match WebTransportConnectRequest::from_headers(&hdrs) {
                    Ok(req) => {
                        if !req.path.starts_with(&self.expected_wt_path_prefix) && req.path != "/" {
                            poll.actions.push(UnderlayAction::CloseConnection {
                                code: 0x0101,
                                reason: "invalid WebTransport path".to_owned(),
                            });
                            return;
                        }
                        let (ver, selected_proto) =
                            negotiate_wt_subprotocol(&req.available_protocols);
                        self.negotiated_version = ver;
                        let sid = u64::from(stream_id);
                        self.wt_session_id = Some(sid);
                        self.wt_connect_stream = Some(stream_id);
                        self.wt_connect_established = true;

                        if let Ok(resp_bytes) =
                            WebTransportConnectRequest::encode_accept_response(selected_proto)
                        {
                            poll.actions.push(UnderlayAction::WriteRawQuicStream {
                                stream_id,
                                bytes: resp_bytes,
                                fin: false,
                            });
                        }
                        poll.events.push(UnderlayEvent::SessionReady {
                            kind: MoqUnderlayKind::WebTransport,
                            version: ver,
                        });
                        // Flush any buffered out-of-order WebTransport child streams
                        self.flush_early_wt_streams(poll);
                        if fin {
                            poll.events.push(UnderlayEvent::SessionClosed {
                                reason: "WebTransport CONNECT stream closed by peer".to_owned(),
                            });
                        }
                    }
                    Err(e) => {
                        poll.actions.push(UnderlayAction::CloseConnection {
                            code: 0x010B, // H3_MESSAGE_ERROR
                            reason: e.to_string(),
                        });
                    }
                }
            }
            Ok(Some(_)) | Ok(None) => {
                if fin {
                    self.pending_bi.remove(&stream_id);
                    poll.actions.push(UnderlayAction::CloseConnection {
                        code: 0x0108,
                        reason: "truncated WebTransport CONNECT request".to_owned(),
                    });
                }
            }
            Err(e) => {
                self.pending_bi.remove(&stream_id);
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0108,
                    reason: e.to_string(),
                });
            }
        }
    }

    fn handle_client_wt_connect_response(
        &mut self,
        data: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) {
        if self.wt_connect_rx_buf.len().saturating_add(data.len()) > MAX_PRE_CONNECT_BYTES {
            poll.actions.push(UnderlayAction::CloseConnection {
                code: 0x0107,
                reason: "WebTransport CONNECT response buffer limit exceeded".to_owned(),
            });
            return;
        }
        self.wt_connect_rx_buf.extend_from_slice(data);
        loop {
            match H3Frame::try_decode(&mut self.wt_connect_rx_buf) {
                Ok(Some(H3Frame::Headers(hdrs))) => {
                    match WebTransportConnectResponse::from_headers(&hdrs) {
                        Ok(resp) if (200..300).contains(&resp.status) => {
                            if let Some(proto) = resp.selected_protocol.as_deref() {
                                if proto == "moqt" {
                                    self.negotiated_version = MoqtVersion::V1;
                                } else if proto == "moqt-23" {
                                    self.negotiated_version = MoqtVersion::Draft23;
                                }
                            }
                            self.wt_connect_established = true;
                            poll.events.push(UnderlayEvent::SessionReady {
                                kind: MoqUnderlayKind::WebTransport,
                                version: self.negotiated_version,
                            });
                            self.flush_early_wt_streams(poll);
                            break;
                        }
                        Ok(resp) => {
                            let reason = format!(
                                "WebTransport Extended CONNECT rejected with HTTP status {}",
                                resp.status
                            );
                            poll.events.push(UnderlayEvent::SessionClosed {
                                reason: reason.clone(),
                            });
                            poll.actions.push(UnderlayAction::CloseConnection {
                                code: 0x0100,
                                reason,
                            });
                            return;
                        }
                        Err(e) => {
                            poll.actions.push(UnderlayAction::CloseConnection {
                                code: 0x010B,
                                reason: e.to_string(),
                            });
                            return;
                        }
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    poll.actions.push(UnderlayAction::CloseConnection {
                        code: 0x0108,
                        reason: e.to_string(),
                    });
                    return;
                }
            }
        }

        if fin {
            poll.events.push(UnderlayEvent::SessionClosed {
                reason: "WebTransport CONNECT stream closed by server".to_owned(),
            });
        }
    }

    fn flush_early_wt_streams(&mut self, poll: &mut UnderlayPoll) {
        let mut bi_streams: Vec<(StreamId, BytesMut, bool)> = self
            .pending_bi
            .drain()
            .map(|(sid, (buf, fin))| (sid, buf, fin))
            .collect();
        let mut uni_streams: Vec<(StreamId, BytesMut, bool)> = self
            .pending_uni
            .drain()
            .map(|(sid, (buf, fin))| (sid, buf, fin))
            .collect();
        bi_streams.sort_by_key(|(sid, ..)| *sid);
        for (sid, buf, fin) in bi_streams {
            self.handle_wt_bi_stream(sid, &buf, fin, poll);
            if poll
                .actions
                .iter()
                .any(|a| matches!(a, UnderlayAction::CloseConnection { .. }))
            {
                return;
            }
        }
        uni_streams.sort_by_key(|(sid, ..)| *sid);
        for (sid, buf, fin) in uni_streams {
            self.handle_wt_uni_stream(sid, &buf, fin, poll);
            if poll
                .actions
                .iter()
                .any(|a| matches!(a, UnderlayAction::CloseConnection { .. }))
            {
                return;
            }
        }
    }

    fn pending_stream_count(&self) -> usize {
        self.pending_bi.len().saturating_add(self.pending_uni.len())
    }

    fn pending_buffered_bytes(&self) -> usize {
        self.pending_bi
            .values()
            .chain(self.pending_uni.values())
            .fold(0usize, |acc, (buf, _)| acc.saturating_add(buf.len()))
    }

    fn drain_peer_h3_control(&mut self) -> MoqFormatResult<()> {
        while let Some(_frame) = H3Frame::try_decode(&mut self.peer_control_buf)? {}
        Ok(())
    }
}

fn parse_alpn_kind_and_version(alpn: &[u8]) -> MoqFormatResult<(MoqUnderlayKind, MoqtVersion)> {
    if alpn == ALPN_H3 {
        Ok((MoqUnderlayKind::WebTransport, MoqtVersion::Draft23))
    } else if alpn == ALPN_MOQT {
        Ok((MoqUnderlayKind::RawQuic, MoqtVersion::V1))
    } else if alpn == ALPN_MOQT_DRAFT23 {
        Ok((MoqUnderlayKind::RawQuic, MoqtVersion::Draft23))
    } else if let Some(rest) = alpn.strip_prefix(b"moqt-")
        && let Ok(s) = std::str::from_utf8(rest)
        && let Ok(n) = s.parse::<u8>()
    {
        Ok((MoqUnderlayKind::RawQuic, MoqtVersion::Draft(n)))
    } else {
        Err(MoqFormatError::ProtocolViolation(format!(
            "unsupported ALPN {:?}",
            String::from_utf8_lossy(alpn)
        )))
    }
}

fn negotiate_wt_subprotocol(available: &[String]) -> (MoqtVersion, Option<&'static str>) {
    for proto in available {
        if proto == "moqt" {
            return (MoqtVersion::V1, Some("moqt"));
        }
        if proto == "moqt-23" {
            return (MoqtVersion::Draft23, Some("moqt-23"));
        }
    }
    (MoqtVersion::Draft23, available.first().map(|_| "moqt-23"))
}

#[cfg(test)]
mod tests {
    use quinn_proto::Side;

    use super::*;

    #[test]
    fn webtransport_rejects_untrusted_origins_before_ready_or_accept() {
        use moq_formats::webtransport::qpack::HeaderField;
        use wire_codec::WireEncode;

        let allowed = "https://yams.zhuwenq.cc";
        for (origins, accepted) in [
            (vec![], true),
            (vec![allowed], true),
            (vec![allowed, allowed], false),
            (vec!["null"], false),
            (vec![""], false),
            (vec!["https://yams.zhuwenq.cc.evil.example"], false),
        ] {
            let mut server = UnderlayFramingEngine::from_alpn(ALPN_H3, "/moq")
                .unwrap()
                .with_browser_origins(BrowserOrigins::Only([allowed.to_owned()].into()));
            let _init = server.on_connection_established();
            let mut headers = vec![
                HeaderField::new(":method", "CONNECT"),
                HeaderField::new(":protocol", "webtransport"),
                HeaderField::new(":scheme", "https"),
                HeaderField::new(":authority", "localhost:4443"),
                HeaderField::new(":path", "/moq"),
            ];
            headers.extend(origins.into_iter().map(|v| HeaderField::new("origin", v)));
            let bytes = H3Frame::Headers(headers).encode_to_bytes().unwrap();
            let poll =
                server.handle_stream_data(StreamId::new(Side::Client, Dir::Bi, 0), &bytes, false);
            if accepted {
                assert!(matches!(
                    poll.events.as_slice(),
                    [UnderlayEvent::SessionReady { .. }]
                ));
            } else {
                assert!(poll.events.is_empty());
                assert!(matches!(
                    poll.actions.as_slice(),
                    [UnderlayAction::CloseConnection { .. }]
                ));
            }
        }
    }

    #[test]
    fn early_webtransport_child_streams_preserve_fin_until_connect_completes() {
        let mut client =
            UnderlayFramingEngine::new_client_from_alpn(ALPN_H3, "localhost:4443", "/moq").unwrap();
        let mut server = UnderlayFramingEngine::from_alpn(ALPN_H3, "/moq").unwrap();

        let connect_sid = StreamId::new(Side::Client, Dir::Bi, 0);
        let client_init = client.on_connection_established();
        let _server_init = server.on_connection_established();
        client.register_client_wt_connect_stream(connect_sid);

        let connect_bytes = client_init
            .actions
            .into_iter()
            .find_map(|a| match a {
                UnderlayAction::OpenClientWtConnectBi { initial_bytes } => Some(initial_bytes),
                _ => None,
            })
            .unwrap();

        // Build early WebTransport child streams targeting session_id == u64::from(connect_sid) == 0
        let wt_session_id = u64::from(connect_sid);
        let mut early_uni = BytesMut::new();
        write_wt_uni_header(wt_session_id, &mut ByteWriter::new(&mut early_uni)).unwrap();
        early_uni.extend_from_slice(b"catalog-snapshot");

        let mut early_bi = BytesMut::new();
        write_wt_bi_header(wt_session_id, &mut ByteWriter::new(&mut early_bi)).unwrap();
        early_bi.extend_from_slice(b"req-payload");

        let uni_sid = StreamId::new(Side::Client, Dir::Uni, 1);
        let bi_sid = StreamId::new(Side::Client, Dir::Bi, 1);

        // Arrive out-of-order on server BEFORE Extended CONNECT headers arrive, with split FIN on bi!
        assert!(
            server
                .handle_stream_data(uni_sid, &early_uni, true)
                .events
                .is_empty()
        );
        assert!(
            server
                .handle_stream_data(bi_sid, &early_bi, false)
                .events
                .is_empty()
        );
        assert!(
            server
                .handle_stream_data(bi_sid, &[], true)
                .events
                .is_empty()
        );

        // Now deliver Extended CONNECT request -> flush_early_wt_streams must preserve fin: true!
        let poll = server.handle_stream_data(connect_sid, &connect_bytes, false);
        assert!(poll.events.contains(&UnderlayEvent::AppUniStreamData {
            stream_id: uni_sid,
            data: Bytes::from_static(b"catalog-snapshot"),
            fin: true,
        }));
        assert!(poll.events.contains(&UnderlayEvent::AppBiStreamData {
            stream_id: bi_sid,
            data: Bytes::from_static(b"req-payload"),
            fin: true,
        }));
    }

    #[test]
    fn pre_connect_webtransport_streams_enforce_count_and_byte_caps() {
        // 1. Stream count cap (> MAX_PRE_CONNECT_STREAMS across pending_bi + pending_uni)
        {
            let mut server = UnderlayFramingEngine::from_alpn(ALPN_H3, "/moq").unwrap();
            let _ = server.on_connection_established();
            let mut early_uni = BytesMut::new();
            write_wt_uni_header(0, &mut ByteWriter::new(&mut early_uni)).unwrap();
            early_uni.extend_from_slice(b"tiny");
            let mut early_bi = BytesMut::new();
            write_wt_bi_header(0, &mut ByteWriter::new(&mut early_bi)).unwrap();
            early_bi.extend_from_slice(b"tiny");

            for idx in 0..(MAX_PRE_CONNECT_STREAMS / 2) as u64 {
                let u = server.handle_stream_data(
                    StreamId::new(Side::Client, Dir::Uni, idx),
                    &early_uni,
                    true,
                );
                assert!(u.actions.is_empty());
                let b = server.handle_stream_data(
                    StreamId::new(Side::Client, Dir::Bi, idx + 1),
                    &early_bi,
                    true,
                );
                assert!(b.actions.is_empty());
            }
            let over = server.handle_stream_data(
                StreamId::new(Side::Client, Dir::Uni, 99),
                &early_uni,
                true,
            );
            assert!(
                over.actions
                    .iter()
                    .any(|a| matches!(a, UnderlayAction::CloseConnection { .. })),
                "{over:?}"
            );
        }

        // 2. Aggregate byte cap (> MAX_PRE_CONNECT_BYTES across pending_bi + pending_uni)
        {
            let mut server = UnderlayFramingEngine::from_alpn(ALPN_H3, "/moq").unwrap();
            let _ = server.on_connection_established();
            let mut big = BytesMut::new();
            write_wt_uni_header(0, &mut ByteWriter::new(&mut big)).unwrap();
            big.extend_from_slice(&vec![0x55; 24 * 1024]);

            for idx in 0..2u64 {
                let p = server.handle_stream_data(
                    StreamId::new(Side::Client, Dir::Uni, idx),
                    &big,
                    false,
                );
                assert!(p.actions.is_empty());
            }
            // 3rd ~24 KiB stream pushes aggregate > 64 KiB -> CloseConnection
            let over = server.handle_stream_data(
                StreamId::new(Side::Client, Dir::Bi, 1),
                &{
                    let mut b = BytesMut::new();
                    write_wt_bi_header(0, &mut ByteWriter::new(&mut b)).unwrap();
                    b.extend_from_slice(&vec![0x66; 24 * 1024]);
                    b
                },
                false,
            );
            assert!(
                over.actions
                    .iter()
                    .any(|a| matches!(a, UnderlayAction::CloseConnection { .. })),
                "{over:?}"
            );
        }
    }
}
