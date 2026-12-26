//! Packet-level tests. Both endpoints use actual TLS and QUIC, with a
//! simulated monotonic clock and deterministic packet loss.

mod legacy;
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
                    alias = moqt.accept_subscribe(
                        id,
                        &track,
                        MoqStandardTrackKind::Video,
                        Some(Location::ZERO),
                        vec![],
                    );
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
