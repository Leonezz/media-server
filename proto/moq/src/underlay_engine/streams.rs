//! Bound reordering before CONNECT while keeping HTTP/3 infrastructure
//! independent from the early application data budget (§4.6).

use std::collections::{BTreeMap, HashSet};

use bytes::{Bytes, BytesMut};
use moq_quinn_proto::{Dir, StreamId};

use moq_formats::{
    errors::MoqFormatError,
    webtransport::{
        H3_FRAME_WEBTRANSPORT_BI_STREAM, H3UniStreamType, WebTransportStreamHeader,
        error_code::{
            H3_EXCESSIVE_LOAD, H3_FRAME_ERROR, H3_ID_ERROR, H3_STREAM_CREATION_ERROR,
            WT_BUFFERED_STREAM_REJECTED, WT_SESSION_GONE,
        },
    },
};
use wire_codec::{ByteReader, WireCodecError, WireDecode};

use super::{FramingResult, UnderlayEvent, UnderlayPoll, WebTransport, invalid};

pub(super) const MAX_PRE_CONNECT_STREAMS: usize = 16;
pub(super) const MAX_PRE_CONNECT_BYTES: usize = 64 * 1024;
pub(super) const MAX_PRE_CONNECT_DATAGRAMS: usize = 32;
const MAX_IGNORED_UNI_STREAMS: usize = 1024;
const MAX_PREFIX: usize = 2 * 8; // Two QUIC varints, including non-minimal encodings.

#[derive(Default)]
pub(super) struct Streams {
    // A FIN on one half of a bidirectional stream does not close the other.
    active: HashSet<StreamId>,
    sending: HashSet<StreamId>,
    ignored: HashSet<StreamId>,
    prefixes: BTreeMap<StreamId, BytesMut>,
    early: BTreeMap<StreamId, EarlyStream>,
    datagrams: Vec<(u64, Bytes)>,
}

struct EarlyStream {
    session_id: u64,
    body: BytesMut,
    fin: bool,
}

impl Streams {
    pub(super) fn register_local(&mut self, id: StreamId) {
        if id.dir() == Dir::Bi {
            self.active.insert(id);
        }
        self.sending.insert(id);
    }

    pub(super) fn release_send(&mut self, id: StreamId) {
        self.sending.remove(&id);
    }

    pub(super) fn associated(&self, id: StreamId) -> bool {
        self.active.contains(&id) || self.sending.contains(&id)
    }

    pub(super) fn take_session(&mut self) -> (HashSet<StreamId>, HashSet<StreamId>) {
        (
            std::mem::take(&mut self.active),
            std::mem::take(&mut self.sending),
        )
    }

    pub(super) fn release(&mut self, id: StreamId) {
        self.active.remove(&id);
        self.ignored.remove(&id);
        self.prefixes.remove(&id);
        self.early.remove(&id);
    }

    pub(super) fn discard_early(&mut self) {
        self.early.clear();
        self.prefixes.clear();
        self.datagrams.clear();
    }

    pub(super) fn datagram(
        &mut self,
        active: Option<StreamId>,
        sid: u64,
        data: Bytes,
        poll: &mut UnderlayPoll,
    ) {
        if let Some(id) = active {
            if sid == u64::from(id) {
                poll.events.push(UnderlayEvent::AppDatagram { data });
            }
        } else if self.datagrams.len() < MAX_PRE_CONNECT_DATAGRAMS
            && self
                .datagrams
                .iter()
                .map(|(_, body)| body.len())
                .sum::<usize>()
                .saturating_add(data.len())
                <= MAX_PRE_CONNECT_BYTES
        {
            // Datagrams are unreliable. Drop arrivals beyond either bound.
            self.datagrams.push((sid, data));
        }
    }

    pub(super) fn deliver_early(&mut self, connect: StreamId, poll: &mut UnderlayPoll) {
        let session_id = u64::from(connect);
        for (id, stream) in std::mem::take(&mut self.early) {
            if stream.session_id == session_id {
                self.deliver(id, stream.body.freeze(), stream.fin, poll);
            } else {
                poll.reject(id, WT_BUFFERED_STREAM_REJECTED);
            }
        }
        for (sid, data) in self.datagrams.drain(..) {
            if sid == session_id {
                poll.events.push(UnderlayEvent::AppDatagram { data });
            }
        }
    }

    fn deliver(&mut self, id: StreamId, body: Bytes, fin: bool, poll: &mut UnderlayPoll) {
        if id.dir() == Dir::Bi {
            self.sending.insert(id);
        }
        if !fin {
            self.active.insert(id);
        }
        if !body.is_empty() || fin {
            poll.receive(id, body, fin);
        }
    }

    fn buffer_early(
        &mut self,
        id: StreamId,
        session_id: u64,
        body: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) {
        let full = !self.early.contains_key(&id) && self.early.len() >= MAX_PRE_CONNECT_STREAMS;
        let retained = self.early.values().map(|s| s.body.len()).sum::<usize>();
        if full || retained.saturating_add(body.len()) > MAX_PRE_CONNECT_BYTES {
            self.early.remove(&id);
            poll.reject(id, WT_BUFFERED_STREAM_REJECTED);
            return;
        }
        let stream = self.early.entry(id).or_insert_with(|| EarlyStream {
            session_id,
            body: BytesMut::new(),
            fin: false,
        });
        stream.body.extend_from_slice(body);
        stream.fin |= fin;
    }

    fn partial(
        &mut self,
        id: StreamId,
        bytes: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) -> FramingResult<()> {
        if fin || bytes.len() >= MAX_PREFIX {
            return Err(invalid(
                H3_FRAME_ERROR,
                "truncated HTTP/3 or WebTransport stream prefix",
            ));
        }
        // Before the type is known, reserve only a prefix, not a frame buffer.
        if self.prefixes.len() >= MAX_PRE_CONNECT_STREAMS {
            poll.reject(id, WT_BUFFERED_STREAM_REJECTED);
        } else {
            self.prefixes.insert(id, BytesMut::from(bytes));
        }
        Ok(())
    }
}

impl WebTransport {
    pub(super) fn stream_data(
        &mut self,
        id: StreamId,
        data: &[u8],
        fin: bool,
        poll: &mut UnderlayPoll,
    ) -> FramingResult<()> {
        if self.connect.stream() == Some(id) {
            return self.connect_data(id, data, fin, poll);
        }
        if self.connect.is_closed()
            && (self.control.critical(id)
                || id.initiator() == self.endpoint.side()
                || self.streams.active.contains(&id))
        {
            return Ok(());
        }
        if self.control.critical(id) {
            return self.critical_data(id, data, fin, poll);
        }
        if self.streams.ignored.contains(&id) {
            if fin {
                self.streams.ignored.remove(&id);
            }
            return Ok(());
        }
        if self.streams.active.contains(&id) {
            if fin {
                self.streams.active.remove(&id);
            }
            poll.receive(id, Bytes::copy_from_slice(data), fin);
            return Ok(());
        }
        if id.initiator() == self.endpoint.side() {
            return Err(invalid(
                H3_STREAM_CREATION_ERROR,
                "unregistered local stream",
            ));
        }
        if let Some(stream) = self.streams.early.get(&id) {
            self.streams
                .buffer_early(id, stream.session_id, data, fin, poll);
            return Ok(());
        }

        // Bound lookahead independently of the first application chunk. A
        // complete stream header must not subject a large live frame to the
        // pre-CONNECT buffer cap.
        let previous = self.streams.prefixes.remove(&id).unwrap_or_default();
        let mut sample = [0u8; MAX_PREFIX];
        sample[..previous.len()].copy_from_slice(&previous);
        let n = data.len().min(MAX_PREFIX - previous.len());
        let len = previous.len() + n;
        sample[previous.len()..len].copy_from_slice(&data[..n]);
        let prefix = &sample[..len];
        let Some((ty, type_len)) = ByteReader::from_slice(prefix).peek_quic_varint().ok() else {
            return self.streams.partial(id, prefix, fin, poll);
        };
        match id.dir() {
            Dir::Bi if ty != H3_FRAME_WEBTRANSPORT_BI_STREAM => {
                return self.start_request(id, &previous, data, fin, poll);
            }
            Dir::Uni => match H3UniStreamType::from_wire(ty) {
                kind @ (H3UniStreamType::Control
                | H3UniStreamType::QpackEncoder
                | H3UniStreamType::QpackDecoder) => {
                    self.control.register(id, kind)?;
                    return self.critical_data(id, &data[type_len - previous.len()..], fin, poll);
                }
                H3UniStreamType::Push => {
                    return Err(invalid(
                        H3_STREAM_CREATION_ERROR,
                        "unexpected HTTP/3 push stream",
                    ));
                }
                H3UniStreamType::Unknown(_) => {
                    if !fin {
                        if self.streams.ignored.len() >= MAX_IGNORED_UNI_STREAMS {
                            return Err(invalid(
                                H3_EXCESSIVE_LOAD,
                                "too many unknown HTTP/3 streams",
                            ));
                        }
                        self.streams.ignored.insert(id);
                    }
                    return Ok(());
                }
                H3UniStreamType::WebTransport => {}
            },
            Dir::Bi => {}
        }
        let (header, rest) = match WebTransportStreamHeader::decode_prefix(prefix) {
            Ok(result) => result,
            Err(MoqFormatError::Wire(WireCodecError::UnexpectedEof { .. })) => {
                return self.streams.partial(id, prefix, fin, poll);
            }
            Err(e) => return Err((H3_ID_ERROR, e)),
        };
        let body = &data[len - rest.len() - previous.len()..];
        if self.connect.is_closed() {
            // This WT_STREAM raced CONNECT termination on a different QUIC
            // stream. Reject it even while a final DATA write is blocked.
            poll.reject(id, WT_SESSION_GONE);
        } else if let Some(connect) = self.connect.active() {
            if header.session_id != u64::from(connect) {
                poll.reject(id, WT_SESSION_GONE);
            } else {
                self.streams
                    .deliver(id, Bytes::copy_from_slice(body), fin, poll);
            }
        } else {
            self.streams
                .buffer_early(id, header.session_id, body, fin, poll);
        }
        Ok(())
    }
}
