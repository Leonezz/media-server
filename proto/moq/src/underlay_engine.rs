//! One MOQT session per QUIC connection. Native QUIC negotiates the
//! version in TLS. On h3, ALPN selects only the HTTP transport and the
//! version is not established until Extended CONNECT succeeds.
mod connect;
mod control;
mod streams;

use std::{collections::HashSet, fmt};

use bytes::Bytes;
use moq_quinn_proto::{Dir, Side, StreamId};
use serde::{Deserialize, Serialize};

use moq_formats::{
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{ALPN_H3, ALPN_MOQT, MoqtVersion},
    webtransport::{
        H3Frame, WebTransportConnectRequest, WebTransportStreamHeader, WebTransportStreamKind,
        decode_wt_datagram, encode_wt_datagram,
        error_code::{
            H3_CLOSED_CRITICAL_STREAM, H3_ID_ERROR, WT_REQUIREMENTS_NOT_MET, WT_SESSION_GONE,
        },
    },
};
use utils::net::BrowserOrigins;
use wire_codec::WireEncode;

use crate::errors::MoqProtoError;

use self::{
    connect::{Connect, Endpoint},
    control::PeerControl,
    streams::Streams,
};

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

#[derive(Clone, PartialEq, Eq)]
pub enum UnderlayAction {
    /// Open a local HTTP/3 Control unidirectional stream (`0x00` + `SETTINGS`).
    OpenH3ControlUni { initial_bytes: Bytes },
    /// Open the client HTTP/3 Extended `CONNECT :protocol=webtransport-h3` bidirectional stream.
    OpenClientWtConnectBi { initial_bytes: Bytes },
    /// Write framing bytes directly onto an existing QUIC stream.
    WriteRawQuicStream {
        stream_id: StreamId,
        bytes: Bytes,
        fin: bool,
    },
    /// Stop reading this stream and reset its send half if bidirectional.
    /// Rejection of a buffered stream does not close the session.
    RejectStream { stream_id: StreamId, code: u64 },
    /// Close the entire QUIC connection with an application/H3 error code.
    CloseConnection { code: u64, reason: String },
}

impl fmt::Debug for UnderlayAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenH3ControlUni { initial_bytes } => f
                .debug_struct("OpenH3ControlUni")
                .field("len", &initial_bytes.len())
                .finish(),
            Self::OpenClientWtConnectBi { initial_bytes } => f
                .debug_struct("OpenClientWtConnectBi")
                .field("len", &initial_bytes.len())
                .finish(),
            Self::WriteRawQuicStream {
                stream_id,
                bytes,
                fin,
            } => f
                .debug_struct("WriteRawQuicStream")
                .field("stream_id", stream_id)
                .field("len", &bytes.len())
                .field("fin", fin)
                .finish(),
            Self::RejectStream { stream_id, code } => f
                .debug_struct("RejectStream")
                .field("stream_id", stream_id)
                .field("code", code)
                .finish(),
            Self::CloseConnection { code, .. } => f
                .debug_struct("CloseConnection")
                .field("code", code)
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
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
        stream_id: StreamId,
        code: u32,
        reason: String,
    },
}

impl fmt::Debug for UnderlayEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionReady { kind, version } => f
                .debug_struct("SessionReady")
                .field("kind", kind)
                .field("version", version)
                .finish(),
            Self::AppBiStreamData {
                stream_id,
                data,
                fin,
            }
            | Self::AppUniStreamData {
                stream_id,
                data,
                fin,
            } => f
                .debug_struct("AppStreamData")
                .field("stream_id", stream_id)
                .field("len", &data.len())
                .field("fin", fin)
                .finish(),
            Self::AppDatagram { data } => f
                .debug_struct("AppDatagram")
                .field("len", &data.len())
                .finish(),
            Self::SessionClosed { .. } => f.write_str("SessionClosed"),
        }
    }
}

#[derive(Debug, Default)]
pub struct UnderlayPoll {
    pub failure: Option<MoqProtoError>,
    pub actions: Vec<UnderlayAction>,
    pub events: Vec<UnderlayEvent>,
}

const MISSING_WT_SETTINGS: &str = "missing required WebTransport SETTINGS";

impl UnderlayPoll {
    #[track_caller]
    fn malformed(&mut self, code: u64, error: MoqFormatError) {
        if self.failure.is_none() {
            // PeerControl emits REQUIREMENTS_NOT_MET only for missing SETTINGS.
            // Never echo a decoder error or a peer-provided field in a QUIC close.
            let reason = if code == WT_REQUIREMENTS_NOT_MET {
                MISSING_WT_SETTINGS
            } else {
                "malformed WebTransport message"
            };
            self.failure = Some(MoqProtoError::decode(error, "moq.webtransport"));
            self.actions.push(UnderlayAction::CloseConnection {
                code,
                reason: reason.into(),
            });
        }
    }
}

const MAX_H3_BUFFER: usize = 64 * 1024;
const PROTOCOL: &str = MoqtVersion::Draft23.protocol();

type FramingResult<T> = Result<T, (u64, MoqFormatError)>;

fn invalid(code: u64, reason: &'static str) -> (u64, MoqFormatError) {
    (code, MoqFormatError::WebTransportFraming(reason.into()))
}

impl UnderlayPoll {
    fn ready(&mut self, kind: MoqUnderlayKind) {
        self.events.push(UnderlayEvent::SessionReady {
            kind,
            version: MoqtVersion::Draft23,
        });
    }

    fn receive(&mut self, stream_id: StreamId, data: Bytes, fin: bool) {
        self.events.push(match stream_id.dir() {
            Dir::Bi => UnderlayEvent::AppBiStreamData {
                stream_id,
                data,
                fin,
            },
            Dir::Uni => UnderlayEvent::AppUniStreamData {
                stream_id,
                data,
                fin,
            },
        });
    }

    fn reject(&mut self, stream_id: StreamId, code: u64) {
        self.actions
            .push(UnderlayAction::RejectStream { stream_id, code });
    }
}

/// Only h3 needs stream demultiplexing and a second negotiation step.
pub struct UnderlayFramingEngine {
    role: MoqEndpointRole,
    wt: Option<Box<WebTransport>>,
}

impl fmt::Debug for UnderlayFramingEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnderlayFramingEngine")
            .field("role", &self.role)
            .field("kind", &self.kind())
            .field("negotiated_version", &self.negotiated_version())
            .finish_non_exhaustive()
    }
}

struct WebTransport {
    endpoint: Endpoint,
    control: PeerControl,
    local_control: Option<StreamId>,
    connect: Connect,
    streams: Streams,
}

impl WebTransport {
    fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            control: PeerControl::default(),
            local_control: None,
            connect: Connect::default(),
            streams: Streams::default(),
        }
    }

    fn active_session_id(&self) -> MoqFormatResult<u64> {
        self.connect.active().map(u64::from).ok_or_else(|| {
            MoqFormatError::WebTransportFraming("WebTransport CONNECT is not active".into())
        })
    }

    fn fail(&mut self, poll: &mut UnderlayPoll, code: u64, error: MoqFormatError) {
        self.connect.close();
        self.streams.discard_early();
        // Never expose an intermediate acceptance from a failed input batch.
        self.connect.pending_status = None;
        poll.actions.clear();
        poll.events.clear();
        poll.malformed(code, error);
    }
}

impl UnderlayFramingEngine {
    pub(crate) fn with_browser_origins(mut self, origins: BrowserOrigins) -> Self {
        if let Some(wt) = &mut self.wt
            && let Endpoint::Server {
                browser_origins, ..
            } = &mut wt.endpoint
        {
            *browser_origins = origins;
        }
        self
    }

    pub fn from_alpn(
        alpn: &[u8],
        expected_wt_path_prefix: impl Into<String>,
        reset_stream_at: bool,
    ) -> MoqFormatResult<Self> {
        Self::new(alpn, MoqEndpointRole::Server, || Endpoint::Server {
            path_prefix: expected_wt_path_prefix.into(),
            browser_origins: BrowserOrigins::Any,
            reset_stream_at,
        })
    }

    pub fn new_client_from_alpn(
        alpn: &[u8],
        authority: impl Into<String>,
        path: impl Into<String>,
    ) -> MoqFormatResult<Self> {
        Self::new(alpn, MoqEndpointRole::Client, || {
            Endpoint::Client(WebTransportConnectRequest {
                authority: authority.into(),
                path: path.into(),
                available_protocols: vec![PROTOCOL.to_owned()],
            })
        })
    }

    fn new(
        alpn: &[u8],
        role: MoqEndpointRole,
        endpoint: impl FnOnce() -> Endpoint,
    ) -> MoqFormatResult<Self> {
        let wt = match alpn {
            ALPN_MOQT => None,
            ALPN_H3 => Some(Box::new(WebTransport::new(endpoint()))),
            _ => {
                return Err(MoqFormatError::ProtocolViolation(
                    "missing or unsupported ALPN".into(),
                ));
            }
        };
        Ok(Self { role, wt })
    }

    pub const fn role(&self) -> MoqEndpointRole {
        self.role
    }

    pub const fn kind(&self) -> MoqUnderlayKind {
        if self.wt.is_some() {
            MoqUnderlayKind::WebTransport
        } else {
            MoqUnderlayKind::RawQuic
        }
    }

    pub fn negotiated_version(&self) -> Option<MoqtVersion> {
        if let Some(wt) = &self.wt {
            wt.connect.active()?;
        }
        Some(MoqtVersion::Draft23)
    }

    /// A STOP_SENDING on the local HTTP/3 control stream is connection-fatal.
    pub(crate) fn register_local_h3_control(&mut self, id: StreamId) {
        if let Some(wt) = &mut self.wt {
            wt.local_control = Some(id);
        }
    }

    /// Bind the client-initiated bidirectional stream allocated for our CONNECT.
    pub fn register_client_wt_connect_stream(&mut self, id: StreamId) {
        if let Some(wt) = &mut self.wt
            && self.role == MoqEndpointRole::Client
            && id.initiator() == Side::Client
            && id.dir() == Dir::Bi
        {
            wt.connect.register_client_stream(id);
        }
    }

    /// Only the initiator sends a WT_STREAM prefix (§4.3). Response bytes
    /// on a local request stream already belong to that application stream.
    pub fn register_local_app_stream(&mut self, id: StreamId) {
        if let Some(wt) = &mut self.wt
            && let Some(connect) = wt.connect.active()
            && id != connect
            && id.initiator() == wt.endpoint.side()
        {
            wt.streams.register_local(id);
        }
    }

    pub(crate) fn release_send(&mut self, id: StreamId) {
        if let Some(wt) = &mut self.wt {
            wt.streams.release_send(id);
        }
    }

    pub(crate) fn active_connect(&self) -> Option<StreamId> {
        self.wt.as_ref()?.connect.active()
    }

    pub(crate) fn associated(&self, id: StreamId) -> bool {
        self.wt.as_ref().is_some_and(|wt| wt.streams.associated(id))
    }

    pub(crate) fn take_session_streams(&mut self) -> (HashSet<StreamId>, HashSet<StreamId>) {
        self.wt
            .as_mut()
            .map(|wt| {
                wt.connect.drain();
                wt.streams.take_session()
            })
            .unwrap_or_default()
    }

    /// Called once by the QUIC driver on Connected, after checking ALPN and
    /// datagram support. CONNECT must wait for this connection's peer SETTINGS.
    pub fn on_connection_established(&mut self) -> UnderlayPoll {
        let mut poll = UnderlayPoll::default();
        if let Some(wt) = &self.wt {
            let initial_bytes = match &wt.endpoint {
                Endpoint::Server {
                    reset_stream_at, ..
                } => H3Frame::encode_server_control_stream_init(*reset_stream_at),
                Endpoint::Client(_) => H3Frame::encode_client_control_stream_init(),
            };
            poll.actions
                .push(UnderlayAction::OpenH3ControlUni { initial_bytes });
        } else {
            poll.ready(MoqUnderlayKind::RawQuic);
        }
        poll
    }

    pub fn encode_local_stream_open_prefix(&self, dir: Dir) -> MoqFormatResult<Option<Bytes>> {
        let Some(wt) = &self.wt else { return Ok(None) };
        let kind = match dir {
            Dir::Bi => WebTransportStreamKind::Bi,
            Dir::Uni => WebTransportStreamKind::Uni,
        };
        WebTransportStreamHeader {
            kind,
            session_id: wt.active_session_id()?,
        }
        .encode_to_bytes()
        .map(Some)
    }

    pub fn wrap_outgoing_datagram(&self, payload: Bytes) -> MoqFormatResult<Bytes> {
        let Some(wt) = &self.wt else {
            return Ok(payload);
        };
        encode_wt_datagram(wt.active_session_id()?, &payload)
    }

    pub fn handle_datagram(&mut self, dgram: Bytes) -> UnderlayPoll {
        let mut poll = UnderlayPoll::default();
        if let Some(wt) = &mut self.wt {
            if !wt.connect.is_closed() {
                match decode_wt_datagram(dgram) {
                    Ok((sid, body)) => {
                        wt.streams
                            .datagram(wt.connect.active(), sid, body, &mut poll)
                    }
                    Err(e) => wt.fail(&mut poll, H3_ID_ERROR, e),
                }
            }
        } else {
            poll.events.push(UnderlayEvent::AppDatagram { data: dgram });
        }
        poll
    }

    /// Retire framing on RESET or STOP without reporting a FIN. An HTTP/3
    /// critical stream or the sole CONNECT also terminates this connection.
    pub(crate) fn release_stream(&mut self, id: StreamId) -> Option<u64> {
        let wt = self.wt.as_mut()?;
        wt.streams.release(id);
        let code = if wt.control.critical(id) || wt.local_control == Some(id) {
            H3_CLOSED_CRITICAL_STREAM
        } else if wt.connect.stream() == Some(id) {
            WT_SESSION_GONE
        } else {
            return None;
        };
        wt.connect.close();
        wt.streams.discard_early();
        Some(code)
    }

    pub fn handle_stream_data(&mut self, id: StreamId, data: &[u8], fin: bool) -> UnderlayPoll {
        let mut poll = UnderlayPoll::default();
        if let Some(wt) = &mut self.wt {
            if (!wt.connect.is_closed() || wt.connect.stream().is_some())
                && let Err((code, error)) = wt.stream_data(id, data, fin, &mut poll)
            {
                wt.fail(&mut poll, code, error);
            }
        } else {
            poll.receive(id, Bytes::copy_from_slice(data), fin);
        }
        poll
    }
}

#[cfg(test)]
mod tests;
