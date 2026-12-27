//! A single CONNECT stream owns the WebTransport session. HTTP/3 streams
//! can be reordered, so a complete request may still be waiting on SETTINGS.

use moq_quinn_proto::{Side, StreamId};
use tokio_util::bytes::BytesMut;

use moq_formats::webtransport::{
    H3_FRAME_WEBTRANSPORT_BI_STREAM, H3Frame, WebTransportConnectRequest,
    WebTransportConnectResponse, WebTransportVersion,
    error_code::{
        H3_EXCESSIVE_LOAD, H3_FRAME_ERROR, H3_FRAME_UNEXPECTED, H3_MESSAGE_ERROR, H3_NO_ERROR,
        H3_REQUEST_INCOMPLETE, H3_REQUEST_REJECTED, H3_STREAM_CREATION_ERROR, WT_ALPN_ERROR,
    },
    qpack::HeaderField,
    valid_origin,
};
use utils::net::BrowserOrigins;
use wire_codec::ByteReader;

use super::{
    FramingResult, MAX_H3_BUFFER, MoqProtoError, MoqUnderlayKind, PROTOCOL, UnderlayAction,
    UnderlayEvent, UnderlayFramingEngine, UnderlayPoll, WebTransport, invalid,
};

pub(super) enum Endpoint {
    Server {
        path_prefix: String,
        browser_origins: BrowserOrigins,
        reset_stream_at: bool,
    },
    Client(WebTransportConnectRequest),
}

impl Endpoint {
    pub(super) fn side(&self) -> Side {
        match self {
            Self::Server { .. } => Side::Server,
            Self::Client(_) => Side::Client,
        }
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Waiting,
    Opening,
    Headers(StreamId),
    /// The server has queued a successful response. Quinn may still be blocked.
    Responding(StreamId),
    Established(StreamId),
    Closed,
}

#[derive(Default)]
pub(super) struct Connect {
    phase: Phase,
    rx: BytesMut,
    // A diagnostic about the response we queued, independent of session readiness.
    pub(super) pending_status: Option<u16>,
}

impl Connect {
    pub(super) fn active(&self) -> Option<StreamId> {
        match self.phase {
            Phase::Established(id) => Some(id),
            _ => None,
        }
    }

    pub(super) fn stream(&self) -> Option<StreamId> {
        match self.phase {
            Phase::Headers(id) | Phase::Responding(id) | Phase::Established(id) => Some(id),
            _ => None,
        }
    }

    pub(super) fn register_client_stream(&mut self, id: StreamId) {
        if matches!(self.phase, Phase::Opening) {
            self.phase = Phase::Headers(id);
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        matches!(self.phase, Phase::Closed)
    }

    pub(super) fn close(&mut self) {
        self.phase = Phase::Closed;
        self.rx = BytesMut::new();
    }
}

impl UnderlayFramingEngine {
    pub(crate) fn take_server_connect_status(&mut self) -> Option<u16> {
        self.wt.as_mut()?.connect.pending_status.take()
    }

    /// The driver calls this after QUIC has accepted the last pending byte,
    /// including after a writable retry. Only the server's pending successful
    /// CONNECT response can commit a session, and it commits exactly once.
    pub(crate) fn on_stream_write_complete(&mut self, stream_id: StreamId) -> Option<UnderlayPoll> {
        let wt = self.wt.as_mut()?;
        if !matches!(wt.connect.phase, Phase::Responding(id) if id == stream_id) {
            return None;
        }
        let mut poll = UnderlayPoll::default();
        wt.establish(stream_id, &mut poll);
        // DATA on CONNECT may have arrived with the request or during a
        // blocked write. It belongs to the session only after the 2xx (§3.2).
        if let Err((code, error)) = wt.drive_connect(stream_id, false, &mut poll) {
            wt.fail(&mut poll, code, error);
        }
        Some(poll)
    }
}

impl WebTransport {
    pub(super) fn settings_received(&mut self, poll: &mut UnderlayPoll) -> FramingResult<()> {
        match &self.endpoint {
            Endpoint::Client(request) => {
                let Some(settings) = &self.control.settings else {
                    return Ok(());
                };
                let initial_bytes = request
                    .encode_request_with_limit(settings.max_field_section_size)
                    .map_err(|e| (H3_MESSAGE_ERROR, e))?;
                self.connect.phase = Phase::Opening;
                poll.actions
                    .push(UnderlayAction::OpenClientWtConnectBi { initial_bytes });
            }
            Endpoint::Server {
                reset_stream_at, ..
            } => {
                if !reset_stream_at
                    && self
                        .control
                        .settings
                        .as_ref()
                        .is_some_and(|s| s.version == WebTransportVersion::Draft17)
                {
                    let extension = crate::errors::QuicExtension::ResetStreamAt;
                    self.connect.close();
                    self.streams.discard_early();
                    poll.failure = Some(MoqProtoError::MissingQuicExtension(extension));
                    poll.actions.push(UnderlayAction::CloseConnection {
                        code: moq_formats::webtransport::error_code::WT_REQUIREMENTS_NOT_MET,
                        reason: extension.missing_reason().into(),
                    });
                    return Ok(());
                }
                if let Some(id) = self.connect.stream() {
                    self.drive_connect(id, false, poll)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn start_request(
        &mut self,
        id: StreamId,
        prefix: &[u8],
        data: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) -> FramingResult<()> {
        if self.endpoint.side() != Side::Server || id.initiator() != Side::Client {
            return Err(invalid(
                H3_STREAM_CREATION_ERROR,
                "unexpected HTTP/3 request stream",
            ));
        }
        // With session-level flow control disabled, a second CONNECT cannot
        // supersede the current stream, even while its headers are pending.
        if !matches!(self.connect.phase, Phase::Waiting) {
            poll.reject(id, H3_REQUEST_REJECTED);
            return Ok(());
        }
        self.connect.phase = Phase::Headers(id);
        self.connect.rx.extend_from_slice(prefix);
        self.connect_data(id, data, fin, poll)
    }

    pub(super) fn connect_data(
        &mut self,
        id: StreamId,
        data: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) -> FramingResult<()> {
        if self.connect.rx.len().saturating_add(data.len()) > MAX_H3_BUFFER {
            return Err(invalid(
                H3_EXCESSIVE_LOAD,
                "WebTransport CONNECT buffer limit",
            ));
        }
        self.connect.rx.extend_from_slice(data);
        if self.control.settings.is_none() || matches!(self.connect.phase, Phase::Responding(_)) {
            // §7.1 gates parsing the request on peer SETTINGS. §3.2 gates
            // processing optimistic capsule bytes on sending the response.
            if fin {
                return Err(invalid(
                    H3_REQUEST_INCOMPLETE,
                    "CONNECT closed before establishment",
                ));
            }
            return Ok(());
        }
        self.drive_connect(id, fin, poll)
    }

    fn drive_connect(
        &mut self,
        id: StreamId,
        fin: bool,
        poll: &mut UnderlayPoll,
    ) -> FramingResult<()> {
        while let Some(ty) = ByteReader::from_slice(&self.connect.rx).try_read_quic_varint() {
            if H3Frame::is_reserved_type(ty)
                || matches!(
                    ty,
                    H3_FRAME_WEBTRANSPORT_BI_STREAM
                        | H3Frame::TYPE_SETTINGS
                        | H3Frame::TYPE_GOAWAY
                        | H3Frame::TYPE_CANCEL_PUSH
                        | H3Frame::TYPE_PUSH_PROMISE
                        | H3Frame::TYPE_MAX_PUSH_ID
                )
                || (ty == H3Frame::TYPE_DATA && self.connect.active().is_none())
                || (ty == H3Frame::TYPE_HEADERS && self.connect.active().is_some())
            {
                return Err(invalid(
                    H3_FRAME_UNEXPECTED,
                    "unexpected frame on CONNECT stream",
                ));
            }
            let Some(frame) = H3Frame::try_decode_bounded(&mut self.connect.rx, MAX_H3_BUFFER)
                .map_err(|e| (H3_FRAME_ERROR, e))?
            else {
                break;
            };
            match frame {
                H3Frame::Headers(headers) => {
                    match &self.endpoint {
                        Endpoint::Server { .. } => {
                            if fin {
                                return Err(invalid(
                                    H3_REQUEST_INCOMPLETE,
                                    "CONNECT request already closed",
                                ));
                            }
                            return self.respond(id, &headers, poll);
                        }
                        Endpoint::Client(_) => self.on_response(id, &headers, fin, poll)?,
                    }
                    if self.connect.is_closed() {
                        return Ok(());
                    }
                }
                H3Frame::Unknown { .. } | H3Frame::Data(_) => {}
                _ => return Err(invalid(H3_FRAME_UNEXPECTED, "unexpected CONNECT frame")),
            }
        }
        if fin {
            if self.connect.active().is_none() || !self.connect.rx.is_empty() {
                return Err(invalid(H3_FRAME_ERROR, "truncated WebTransport CONNECT"));
            }
            self.connect.close();
            poll.events.push(UnderlayEvent::SessionClosed {
                reason: "WebTransport CONNECT stream closed by peer".into(),
            });
        }
        Ok(())
    }

    fn respond(
        &mut self,
        id: StreamId,
        headers: &[HeaderField],
        poll: &mut UnderlayPoll,
    ) -> FramingResult<()> {
        let Endpoint::Server {
            path_prefix,
            browser_origins,
            ..
        } = &self.endpoint
        else {
            return Err(invalid(
                H3_STREAM_CREATION_ERROR,
                "unexpected CONNECT request",
            ));
        };
        let Some(settings) = &self.control.settings else {
            return Ok(());
        };
        let status = request_status(headers, path_prefix, browser_origins, settings.version);
        let accepted = status == HTTP_OK;
        let bytes = WebTransportConnectResponse::encode(
            status,
            accepted.then_some(PROTOCOL),
            settings.max_field_section_size,
            settings.version,
        )
        .map_err(|e| (H3_MESSAGE_ERROR, e))?;
        self.connect.pending_status = Some(status);
        poll.actions.push(UnderlayAction::WriteRawQuicStream {
            stream_id: id,
            bytes,
            fin: !accepted,
        });
        if accepted {
            self.connect.phase = Phase::Responding(id);
        } else {
            // Allow the HTTP error response to drain. Closing QUIC in this
            // same poll would discard the status before it reaches the peer.
            self.connect.close();
            self.streams.discard_early();
        }
        Ok(())
    }

    fn on_response(
        &mut self,
        id: StreamId,
        headers: &[HeaderField],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) -> FramingResult<()> {
        let response =
            WebTransportConnectResponse::from_headers(headers).map_err(|e| (WT_ALPN_ERROR, e))?;
        match response.status {
            100..200 => return Ok(()),
            200..300 => {
                if response.selected_protocol.as_deref() != Some(PROTOCOL) {
                    return Err(invalid(
                        WT_ALPN_ERROR,
                        "missing or unoffered WebTransport protocol",
                    ));
                }
                if fin {
                    return Err(invalid(
                        H3_REQUEST_INCOMPLETE,
                        "CONNECT response already closed",
                    ));
                }
                self.establish(id, poll);
            }
            status => {
                // No automatic redirects for CONNECT, including same-origin redirects.
                self.connect.close();
                self.streams.discard_early();
                poll.failure = Some(MoqProtoError::ConnectRejected(status));
                let reason = "WebTransport Extended CONNECT rejected".to_owned();
                poll.events.push(UnderlayEvent::SessionClosed {
                    reason: reason.clone(),
                });
                poll.actions.push(UnderlayAction::CloseConnection {
                    code: H3_NO_ERROR,
                    reason,
                });
            }
        }
        Ok(())
    }

    fn establish(&mut self, id: StreamId, poll: &mut UnderlayPoll) {
        self.connect.phase = Phase::Established(id);
        poll.ready(MoqUnderlayKind::WebTransport);
        self.streams.deliver_early(id, poll);
    }
}

const HTTP_OK: u16 = 200;
const HTTP_BAD_REQUEST: u16 = 400;
const HTTP_FORBIDDEN: u16 = 403;
const HTTP_METHOD_NOT_ALLOWED: u16 = 405;

fn request_status(
    headers: &[HeaderField],
    prefix: &str,
    origins: &BrowserOrigins,
    version: WebTransportVersion,
) -> u16 {
    let received = headers
        .iter()
        .filter(|h| h.name == "origin")
        .map(|h| h.value.as_str());
    if !received.clone().all(valid_origin) || !origins.allows_request(received.map(str::as_bytes)) {
        return HTTP_FORBIDDEN;
    }
    let Ok(req) = WebTransportConnectRequest::from_headers(headers, version) else {
        return HTTP_BAD_REQUEST;
    };
    let path = req
        .path
        .split_once('?')
        .map_or(req.path.as_str(), |(p, _)| p);
    let prefix = prefix.trim_end_matches('/');
    if !path
        .strip_prefix(prefix)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
    {
        return HTTP_METHOD_NOT_ALLOWED;
    }
    if !req.available_protocols.iter().any(|p| p == PROTOCOL) {
        return HTTP_BAD_REQUEST;
    }
    HTTP_OK
}
