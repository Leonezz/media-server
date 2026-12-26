//! Packet-level tests. Both endpoints use actual TLS and QUIC, with a
//! simulated monotonic clock and deterministic packet loss.

mod legacy;
mod origin;
mod wire;

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use moq_adapter::egress::{MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::{
    primitives::{
        ALPN_H3, ALPN_MOQT, FullTrackName, GroupId, Location, ObjectId, RequestId, TrackNamespace,
    },
    transport::{
        data_streams::FetchHeader,
        error_codes::StreamResetErrorCode,
        params::{GroupOrder, LocationFilter, MessageParameter},
    },
    webtransport::wt_stream_error_to_h3,
};
use moq_quinn_proto::{
    ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig, Event, ReadError, ServerConfig,
    StreamEvent, StreamId, TransportConfig, VarInt,
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::WireEncode;

use crate::{
    connection_driver::{DriverPoll, PendingUniOpen, QuicMoqConnectionDriver},
    moqt_engine::{MoqtSessionEvent, OutboundUniContext},
    tls::{MoqCertVerification, build_quic_client_config},
};

fn client_addr() -> SocketAddr {
    ([127, 0, 0, 1], 50301).into()
}
fn server_addr() -> SocketAddr {
    ([127, 0, 0, 1], 4433).into()
}

#[allow(deprecated)]
fn tls() -> (Arc<rustls::ServerConfig>, String) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let bundle =
        server_utils::tls::ValidatedCertBundle::generate_ephemeral(&provider, "MoQ test", &[], 7)
            .unwrap();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(rustls::sign::SingleCertAndKey::from(
            bundle.certified_key,
        )));
    tls.alpn_protocols = vec![ALPN_H3.to_vec(), ALPN_MOQT.to_vec()];
    (Arc::new(tls), bundle.sha256_hex)
}

fn transport(window: u32) -> Arc<TransportConfig> {
    let mut cfg = TransportConfig::default();
    cfg.stream_receive_window(window.into())
        .datagram_receive_buffer_size(Some(1 << 20));
    Arc::new(cfg)
}

struct Peer {
    addr: SocketAddr,
    ep: Endpoint,
    state: Option<(ConnectionHandle, QuicMoqConnectionDriver)>,
}

impl Peer {
    fn server(tls: Arc<rustls::ServerConfig>, window: u32) -> Self {
        let quic = moq_quinn_proto::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let mut cfg = ServerConfig::with_crypto(Arc::new(quic));
        cfg.transport_config(transport(window));
        Self {
            addr: server_addr(),
            ep: Endpoint::new(
                Arc::new(EndpointConfig::default()),
                Some(Arc::new(cfg)),
                true,
            ),
            state: None,
        }
    }

    fn client(now: Instant, alpn: &[u8], hash: String, window: u32) -> Self {
        let mut cfg = build_quic_client_config(
            &[alpn.to_vec()],
            MoqCertVerification::PinnedSha256Hex(vec![hash]),
            Duration::from_secs(15),
            None,
        )
        .unwrap();
        cfg.transport_config(transport(window));
        let mut ep = Endpoint::new(Arc::new(EndpointConfig::default()), None, true);
        let (ch, conn) = ep.connect(now, cfg, server_addr(), "localhost").unwrap();
        let drv = QuicMoqConnectionDriver::new_client(
            now,
            conn,
            "localhost:4433",
            "/moq/live/camera",
            None,
            false,
            Default::default(),
        );
        Self {
            addr: client_addr(),
            ep,
            state: Some((ch, drv)),
        }
    }

    fn driver(&mut self) -> &mut QuicMoqConnectionDriver {
        &mut self.state.as_mut().unwrap().1
    }

    fn receive(&mut self, now: Instant, from: SocketAddr, packet: BytesMut) {
        let mut reply = Vec::new();
        match self
            .ep
            .handle(now, from, Some(self.addr.ip()), None, packet, &mut reply)
        {
            Some(DatagramEvent::NewConnection(incoming)) => {
                assert!(self.state.is_none());
                let (ch, conn) = self.ep.accept(incoming, now, &mut reply, None).unwrap();
                let drv = QuicMoqConnectionDriver::new(now, conn, "/moq", Default::default());
                self.state = Some((ch, drv));
            }
            Some(DatagramEvent::ConnectionEvent(_, event)) => {
                self.driver().handle_connection_event(now, event)
            }
            Some(DatagramEvent::Response(_)) => panic!("unexpected stateless QUIC response"),
            None => {}
        }
    }

    fn drive(&mut self, now: Instant) -> DriverPoll {
        let Some((ch, drv)) = &mut self.state else {
            return DriverPoll::default();
        };
        if drv.next_timeout().is_some_and(|t| t <= now) {
            drv.handle_timeout(now);
        }
        let mut poll = drv.drive(now);
        for event in poll.endpoint_events.drain(..) {
            if let Some(reply) = self.ep.handle_event(*ch, event) {
                drv.handle_connection_event(now, reply);
            }
        }
        poll
    }

    /// Drive QUIC alone when a test needs to inspect HTTP/3 or application
    /// bytes before the local connection driver can consume them.
    fn poll_raw(
        &mut self,
        now: Instant,
    ) -> Result<Vec<StreamId>, moq_quinn_proto::ConnectionError> {
        let mut opened_streams = Vec::new();
        let (ch, drv) = self.state.as_mut().unwrap();
        let conn = &mut drv.conn;
        if conn.poll_timeout().is_some_and(|due| due <= now) {
            conn.handle_timeout(now);
        }
        while let Some(event) = conn.poll() {
            match event {
                Event::Stream(StreamEvent::Opened { dir }) => {
                    while let Some(opened) = conn.streams().accept(dir) {
                        opened_streams.push(opened);
                    }
                }
                Event::ConnectionLost { reason } => return Err(reason),
                _ => {}
            }
        }
        while let Some(event) = conn.poll_endpoint_events() {
            if let Some(reply) = self.ep.handle_event(*ch, event) {
                conn.handle_event(reply);
            }
        }
        Ok(opened_streams)
    }

    fn events(&mut self, now: Instant) -> Vec<MoqtSessionEvent> {
        let poll = self.drive(now);
        assert!(poll.close_reason.is_none(), "{:?}: {poll:?}", self.addr);
        poll.moqt_events
    }

    fn packets(&mut self, now: Instant, drop_reset: &mut bool) -> Vec<BytesMut> {
        let Some((_, drv)) = &mut self.state else {
            return vec![];
        };
        let mut packets = vec![];
        let mut scratch = Vec::new();
        loop {
            let before = drv.conn.stats().frame_tx.reset_stream_at;
            let Some(tx) = drv.poll_transmit(now, 1, &mut scratch) else {
                break;
            };
            if *drop_reset && drv.conn.stats().frame_tx.reset_stream_at > before {
                *drop_reset = false;
            } else {
                packets.push(BytesMut::from(&scratch[..tx.size]));
            }
        }
        packets
    }

    fn send(&mut self, now: Instant, other: &mut Self) {
        for packet in self.packets(now, &mut false) {
            other.receive(now, self.addr, packet);
        }
    }
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    reset: Option<(u64, u64)>,
    fin: bool,
}

impl Capture {
    fn read(&mut self, receiver: &mut Peer, id: StreamId) {
        if self.fin || self.reset.is_some() {
            return;
        }
        let mut recv = receiver.driver().conn.recv_stream(id);
        let Ok(mut chunks) = recv.read(true) else {
            return;
        };
        loop {
            match chunks.next(8192) {
                Ok(Some(chunk)) => self.bytes.extend_from_slice(&chunk.bytes),
                Ok(None) => {
                    self.fin = true;
                    break;
                }
                Err(ReadError::Blocked) => break,
                Err(ReadError::Reset {
                    error_code,
                    final_size,
                }) => {
                    self.reset = Some((error_code.into_inner(), final_size));
                    break;
                }
            }
        }
        let _ = chunks.finalize();
    }
}

fn pair(alpn: &[u8], window: u32) -> (Instant, Peer, Peer) {
    let mut now = Instant::now();
    let (config, hash) = tls();
    let mut server = Peer::server(config, window);
    let mut client = Peer::client(now, alpn, hash, window);
    for _ in 0..2000 {
        now += Duration::from_millis(1);
        client.events(now);
        client.send(now, &mut server);
        server.events(now);
        server.send(now, &mut client);
        if [&mut server, &mut client].into_iter().all(|peer| {
            peer.state.as_ref().is_some_and(|(_, drv)| {
                drv.conn.peer_supports_reset_stream_at()
                    && drv.moqt().is_some_and(|m| m.is_setup_completed())
            })
        }) {
            return (now, client, server);
        }
    }
    panic!("TLS + MoQ setup timed out with window {window}");
}

#[test]
fn blocked_derived_publish_is_skipped_once_while_direct_publish_waits_for_credit() {
    use crate::moqt_engine::DiscoveryEvent;
    use MoqtSessionEvent::{Discovery, PublishRequested, RequestCancelled};

    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (mut now, mut client, mut server) = pair(alpn, 2048);
        // Keep collecting after the first event so duplicate skips and retries are visible.
        let mut exchange = |client: &mut Peer, server: &mut Peer| {
            let (mut at_client, mut at_server) = (vec![], vec![]);
            for _ in 0..64 {
                now += Duration::from_millis(1);
                at_client.extend(client.events(now));
                client.send(now, server);
                at_server.extend(server.events(now));
                server.send(now, client);
            }
            (at_client, at_server)
        };
        let ns = TrackNamespace::from_yams_stream("live", "camera");
        let parent = client
            .driver()
            .moqt_mut()
            .unwrap()
            .send_subscribe_tracks(ns.clone(), vec![])
            .unwrap();
        let (at_client, at_server) = exchange(&mut client, &mut server);
        assert!(at_client.is_empty());
        assert!(matches!(at_server.as_slice(), [
            Discovery(DiscoveryEvent::SubscribeTracksRequested { request, .. })
        ] if request.request_id == parent));
        assert!(server.driver().moqt_mut().unwrap().accept_discovery(parent));

        // Reserve every server-initiated bidi stream in Quinn itself. No application
        // bytes are sent on them, and the parent still has its own response stream.
        let limit = client.driver().conn.max_concurrent_streams(Dir::Bi);
        for _ in 0..limit {
            assert!(server.driver().conn.streams().open(Dir::Bi).is_some());
        }
        assert_eq!(server.driver().conn.streams().open(Dir::Bi), None);
        let skipped = FullTrackName::new(ns.clone(), "video");
        let direct = FullTrackName::new(ns.clone(), "audio");
        let derived = || vec![MessageParameter::SubscribeTracksId(parent)];
        let moqt = server.driver().moqt_mut().unwrap();
        let (child, _) = moqt
            .send_publish(skipped.clone(), derived(), vec![])
            .unwrap();
        let (ordinary, _) = moqt.send_publish(direct.clone(), vec![], vec![]).unwrap();
        let (at_client, at_server) = exchange(&mut client, &mut server);
        assert_eq!(at_server, [RequestCancelled { request_id: child }]);
        assert_eq!(
            at_client,
            [
                Discovery(DiscoveryEvent::DiscoveryAccepted { request_id: parent }),
                Discovery(DiscoveryEvent::PublishSkipped {
                    request_id: parent,
                    track: skipped
                }),
            ]
        );
        let drv = server.driver();
        assert_eq!(drv.pending_bi_opens.len(), 1);
        assert_eq!(drv.pending_bi_opens[0].request_id, ordinary);
        assert!(drv.moqt().unwrap().peer_request_active(parent));

        // A small increase can be coalesced by Quinn. Double the limit to force MAX_STREAMS.
        client
            .driver()
            .conn
            .set_max_concurrent_streams(Dir::Bi, VarInt::from_u64(2 * limit).unwrap());
        let (at_client, at_server) = exchange(&mut client, &mut server);
        assert!(at_server.is_empty());
        assert!(matches!(at_client.as_slice(), [
            PublishRequested { request, .. }
        ] if request.request_id == ordinary && request.track == direct && request.parameters.is_empty()));
        assert!(server.driver().pending_bi_opens.is_empty());

        let fresh = FullTrackName::new(ns, "catalog");
        let (next, _) = server
            .driver()
            .moqt_mut()
            .unwrap()
            .send_publish(fresh.clone(), derived(), vec![])
            .unwrap();
        let (at_client, at_server) = exchange(&mut client, &mut server);
        assert!(at_server.is_empty());
        assert!(matches!(at_client.as_slice(), [
            PublishRequested { request, .. }
        ] if request.request_id == next && request.track == fresh && request.parameters == derived()));
        assert!(server.driver().moqt().unwrap().peer_request_active(parent));
    }
}

#[test]
fn a_lost_fill_reset_preserves_the_subscription_and_later_live_object() {
    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (mut now, mut client, mut server) = pair(alpn, 1);
        let track = FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), "video");
        let fill = MessageParameter::FillParameters(vec![MessageParameter::LocationFilter(
            LocationFilter::RelativeStart { groups: 1 },
        )]);
        let id = client
            .driver()
            .moqt_mut()
            .unwrap()
            .send_subscribe(
                track.clone(),
                Default::default(),
                None,
                LocationFilter::NextObject,
                vec![fill],
            )
            .unwrap();
        let mut alias = None;
        let mut drop_reset = true;
        let mut aborted = false;
        let mut live = false;
        let mut observed_block = false;
        for _ in 0..3000 {
            now += Duration::from_millis(1);
            for event in client.events(now) {
                match event {
                    MoqtSessionEvent::FillAborted {
                        request_id,
                        subscription,
                    } => {
                        assert_eq!((request_id, subscription), (id, id));
                        assert!(!aborted);
                        aborted = true;
                        let moqt = server.driver().moqt_mut().unwrap();
                        assert!(moqt.peer_request_active(id));
                        let obj = PackagedMoqObject {
                            track: MoqStandardTrackKind::Video,
                            group_id: GroupId(1),
                            object_id: ObjectId(0),
                            publisher_priority: Default::default(),
                            properties: vec![],
                            payload: Bytes::from_static(b"still live"),
                            is_keyframe: true,
                        };
                        assert!(
                            moqt.send_subgroup_object(alias.unwrap(), &obj, GroupOrder::Ascending)
                                .unwrap()
                        );
                    }
                    MoqtSessionEvent::InboundObject {
                        request_id,
                        payload,
                        ..
                    } => {
                        assert!(aborted);
                        assert_eq!(request_id, id);
                        assert_eq!(&payload[..], b"still live");
                        live = true;
                    }
                    MoqtSessionEvent::InboundDataReset { .. }
                    | MoqtSessionEvent::FetchStreamFinished { .. } => {
                        panic!("unexpected {event:?}")
                    }
                    _ => {}
                }
            }
            client.send(now, &mut server);
            for event in server.events(now) {
                if let MoqtSessionEvent::SubscribeRequested { request, .. } = event {
                    assert_eq!(request.request_id, id);
                    let moqt = server.driver().moqt_mut().unwrap();
                    alias = moqt.accept_subscribe(id, &track, Some(Location::ZERO), vec![]);
                    assert!(alias.is_some());
                    moqt.abort_fill(id);
                }
            }
            let drv = server.driver();
            if !drv.delivery.fetch_streams(id).is_empty() {
                observed_block = true;
                assert!(drv.has_pending_delivery());
                assert!(drv.reliable.awaiting_ack.is_empty());
            }
            if !drop_reset && !aborted {
                assert!(drv.has_pending_delivery());
            }
            for packet in server.packets(now, &mut drop_reset) {
                client.receive(now, server.addr, packet);
            }
            if live && server.driver().reliable.awaiting_ack.is_empty() {
                break;
            }
        }
        assert!(observed_block && !drop_reset && aborted && live);
        assert!(server.driver().reliable.awaiting_ack.is_empty());
        assert_eq!(client.driver().conn.stats().frame_rx.reset_stream, 0);
        assert!(client.driver().conn.stats().frame_rx.reset_stream_at >= 1);
        assert!(server.driver().conn.stats().frame_tx.reset_stream_at >= 2);
    }
}
