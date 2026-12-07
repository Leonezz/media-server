use std::collections::{HashMap, HashSet};

use moq_formats::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{ALPN_H3, ALPN_MOQT, ALPN_MOQT_DRAFT23, MoqtVersion},
    webtransport::{
        H3_FRAME_WEBTRANSPORT_BI_STREAM, H3Frame, H3UniStreamType, WebTransportConnectRequest,
        decode_wt_datagram, encode_wt_datagram, write_wt_bi_header, write_wt_uni_header,
    },
};
use quinn_proto::{Dir, StreamId};
use serde::{Deserialize, Serialize};
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use wire_codec::{ByteReader, ByteWriter};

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
    /// Open a new server-initiated QUIC unidirectional stream and write initial bytes.
    OpenServerControlUni { initial_bytes: Bytes },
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
        path: Option<String>,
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

/// Stateless/deterministic Sans-I/O underlay adapter unifying Raw QUIC (`moqt` ALPN)
/// and WebTransport over HTTP/3 (`h3` ALPN) behind identical stream & datagram semantics.
#[derive(Debug)]
pub struct UnderlayFramingEngine {
    kind: MoqUnderlayKind,
    expected_wt_path_prefix: String,
    negotiated_version: MoqtVersion,
    wt_session_id: Option<u64>,
    wt_connect_stream: Option<StreamId>,
    peer_h3_control_stream: Option<StreamId>,
    peer_control_buf: BytesMut,
    ignored_uni_streams: HashSet<StreamId>,
    active_app_bi: HashSet<StreamId>,
    active_app_uni: HashSet<StreamId>,
    pending_bi: HashMap<StreamId, BytesMut>,
    pending_uni: HashMap<StreamId, BytesMut>,
}

impl UnderlayFramingEngine {
    pub fn from_alpn(
        alpn: &[u8],
        expected_wt_path_prefix: impl Into<String>,
    ) -> MoqFormatResult<Self> {
        let (kind, version) = if alpn == ALPN_H3 {
            (MoqUnderlayKind::WebTransport, MoqtVersion::Draft23)
        } else if alpn == ALPN_MOQT {
            (MoqUnderlayKind::RawQuic, MoqtVersion::V1)
        } else if alpn == ALPN_MOQT_DRAFT23 {
            (MoqUnderlayKind::RawQuic, MoqtVersion::Draft23)
        } else if let Some(rest) = alpn.strip_prefix(b"moqt-")
            && let Ok(s) = std::str::from_utf8(rest)
            && let Ok(n) = s.parse::<u8>()
        {
            (MoqUnderlayKind::RawQuic, MoqtVersion::Draft(n))
        } else {
            return Err(MoqFormatError::ProtocolViolation(format!(
                "unsupported ALPN {:?}",
                String::from_utf8_lossy(alpn)
            )));
        };

        Ok(Self {
            kind,
            expected_wt_path_prefix: expected_wt_path_prefix.into(),
            negotiated_version: version,
            wt_session_id: None,
            wt_connect_stream: None,
            peer_h3_control_stream: None,
            peer_control_buf: BytesMut::new(),
            ignored_uni_streams: HashSet::new(),
            active_app_bi: HashSet::new(),
            active_app_uni: HashSet::new(),
            pending_bi: HashMap::new(),
            pending_uni: HashMap::new(),
        })
    }

    pub const fn kind(&self) -> MoqUnderlayKind {
        self.kind
    }

    pub const fn negotiated_version(&self) -> MoqtVersion {
        self.negotiated_version
    }

    /// Invoked once when the QUIC TLS handshake completes.
    pub fn on_connection_established(&mut self) -> UnderlayPoll {
        let mut poll = UnderlayPoll::default();
        match self.kind {
            MoqUnderlayKind::RawQuic => {
                poll.events.push(UnderlayEvent::SessionReady {
                    kind: MoqUnderlayKind::RawQuic,
                    version: self.negotiated_version,
                    path: None,
                });
            }
            MoqUnderlayKind::WebTransport => {
                poll.actions.push(UnderlayAction::OpenServerControlUni {
                    initial_bytes: H3Frame::encode_server_control_stream_init(),
                });
            }
        }
        poll
    }

    /// Prefix bytes that must be written at the start of a locally opened application stream.
    pub fn encode_local_stream_open_prefix(&self, dir: Dir) -> MoqFormatResult<Option<Bytes>> {
        match self.kind {
            MoqUnderlayKind::RawQuic => Ok(None),
            MoqUnderlayKind::WebTransport => {
                let sid = self.wt_session_id.ok_or_else(|| {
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
                let sid = self.wt_session_id.ok_or_else(|| {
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
                Ok((sid, body)) if Some(sid) == self.wt_session_id => {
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
            self.peer_control_buf.extend_from_slice(data);
            if let Err(e) = self.drain_peer_h3_control() {
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0109, // H3_SETTINGS_ERROR / FRAME_ERROR
                    reason: e.to_string(),
                });
            }
            return;
        }

        let buf = self.pending_uni.entry(stream_id).or_default();
        buf.extend_from_slice(data);

        let mut peek = ByteReader::from_slice(&buf[..]);
        let start_len = peek.remaining();
        let Some(stype) = peek.try_read_quic_varint() else {
            return;
        };

        match H3UniStreamType::from_wire(stype) {
            H3UniStreamType::Control => {
                let consumed = start_len - peek.remaining();
                let mut rest = self.pending_uni.remove(&stream_id).unwrap();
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
                    self.ignored_uni_streams.insert(stream_id);
                }
            }
            H3UniStreamType::Push => {
                self.pending_uni.remove(&stream_id);
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0105,
                    reason: "client cannot open HTTP/3 push stream".to_owned(),
                });
            }
            H3UniStreamType::WebTransport => {
                let Some(sid) = peek.try_read_quic_varint() else {
                    return; // Wait for full session_id varint
                };
                // Keep buffered if Extended CONNECT hasn't arrived on stream 0 yet (out-of-order QUIC packets)
                let Some(expected_sid) = self.wt_session_id else {
                    return;
                };
                let consumed = start_len - peek.remaining();
                let mut rest = self.pending_uni.remove(&stream_id).unwrap();
                rest.advance(consumed);
                if sid != expected_sid {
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

        let buf = self.pending_bi.entry(stream_id).or_default();
        buf.extend_from_slice(data);

        let mut peek = ByteReader::from_slice(&buf[..]);
        let start_len = peek.remaining();
        let Some(first) = peek.try_read_quic_varint() else {
            return;
        };

        if first == H3_FRAME_WEBTRANSPORT_BI_STREAM {
            let Some(sid) = peek.try_read_quic_varint() else {
                return;
            };
            let Some(expected_sid) = self.wt_session_id else {
                return;
            };
            let consumed = start_len - peek.remaining();
            let mut rest = self.pending_bi.remove(&stream_id).unwrap();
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

        // Otherwise this must be the HTTP/3 Extended CONNECT request stream
        match H3Frame::try_decode(buf) {
            Ok(Some(H3Frame::Headers(hdrs))) => {
                self.pending_bi.remove(&stream_id);
                match WebTransportConnectRequest::from_headers(&hdrs) {
                    Ok(req) => {
                        if !req.path.starts_with(&self.expected_wt_path_prefix) && req.path != "/" {
                            poll.actions.push(UnderlayAction::CloseConnection {
                                code: 0x0101,
                                reason: format!("invalid WebTransport path '{}'", req.path),
                            });
                            return;
                        }
                        let (ver, selected_proto) =
                            negotiate_wt_subprotocol(&req.available_protocols);
                        self.negotiated_version = ver;
                        let sid = u64::from(stream_id);
                        self.wt_session_id = Some(sid);
                        self.wt_connect_stream = Some(stream_id);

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
                            path: Some(req.path),
                        });
                        // Flush any buffered out-of-order WebTransport child streams
                        self.flush_early_wt_streams(poll);
                    }
                    Err(e) => {
                        poll.actions.push(UnderlayAction::CloseConnection {
                            code: 0x010B, // H3_MESSAGE_ERROR
                            reason: e.to_string(),
                        });
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => {}
            Err(e) => {
                self.pending_bi.remove(&stream_id);
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: 0x0108,
                    reason: e.to_string(),
                });
            }
        }
    }

    fn flush_early_wt_streams(&mut self, poll: &mut UnderlayPoll) {
        let bi_keys: Vec<StreamId> = self.pending_bi.keys().copied().collect();
        for sid in bi_keys {
            if let Some(buf) = self.pending_bi.remove(&sid) {
                self.handle_wt_bi_stream(sid, &buf, false, poll);
            }
        }
        let uni_keys: Vec<StreamId> = self.pending_uni.keys().copied().collect();
        for sid in uni_keys {
            if let Some(buf) = self.pending_uni.remove(&sid) {
                self.handle_wt_uni_stream(sid, &buf, false, poll);
            }
        }
    }

    fn drain_peer_h3_control(&mut self) -> MoqFormatResult<()> {
        while let Some(_frame) = H3Frame::try_decode(&mut self.peer_control_buf)? {}
        Ok(())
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
